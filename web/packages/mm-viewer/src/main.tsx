import { lazy, StrictMode, Suspense } from 'react';
import { createRoot } from 'react-dom/client';
import { App } from './App';
import { ErrorBoundary } from './ErrorBoundary';
import { mayShow, whoseFrame } from './frameAddress';
import './styles/tokens.css';
import './styles/viewer.css';

const CreatorFrame = lazy(() => import('./pages/CreatorFrame').then((m) => ({ default: m.CreatorFrame })));

const root = document.getElementById('root');
if (!root) throw new Error('Root element not found');

// Decided once, and without the router: inside a page of somebody else, nothing may lead from the
// frame to another page of this program.
const { pathname } = window.location;
const creator = whoseFrame(pathname);
const isInside = window.parent !== window;

createRoot(root).render(
  <StrictMode>
    {!mayShow(pathname, isInside) ? (
      <p className="mm-page-fallback">This page does not open inside another site.</p>
    ) : creator === null ? (
      <App />
    ) : (
      <ErrorBoundary>
        <Suspense fallback={null}>
          <CreatorFrame name={creator} />
        </Suspense>
      </ErrorBoundary>
    )}
  </StrictMode>,
);
