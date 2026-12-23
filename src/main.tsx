import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { QueryClientProvider } from '@tanstack/react-query'
import { queryClient } from './lib/queryClient'
import { ConfirmProvider } from './components/confirm/ConfirmProvider'
import { ErrorBoundary } from './components/ErrorBoundary'
import { initTelemetryFromServer } from './lib/telemetry'
import { consumeInviteFragment } from './lib/inviteFragment'
import { consumeLinkFragment } from './lib/linkFragment'
import { setReduceMotion, storedReduceMotion } from './lib/reduceMotion'
import { installBearerFetch } from './tv/deviceAuth'
import { initTvMode } from './tv/mode'
import { installPendingTracker } from './tv/pending'
import { packagedSignedOut } from './tv/packaged'
import App from './App'
import './index.css'
import './tv/tv.css'

// Invite fragments are bearer secrets. Consume them before telemetry or React
// can observe the startup URL, including when the visitor is already signed in.
const initialInviteCode = consumeInviteFragment()
consumeLinkFragment()
setReduceMotion(storedReduceMotion())

// Living-room mode (`?tv=1`, a TV user agent, or the TV build). Off, this is
// one class check and the remote controller is never downloaded.
if (initTvMode()) {
  // Before the first request: a paired TV authenticates with its device token.
  installBearerFetch()
  installPendingTracker()
  void import('./tv/start').then((m) => m.startTv())
}

// Injected/build-time telemetry still initialises synchronously inside this
// call; a server-config fetch continues in the background without delaying UI.
// (An unpaired packaged TV cannot read the server config yet; it reloads
// once paired, and this runs then.)
if (!packagedSignedOut()) void initTelemetryFromServer()

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <QueryClientProvider client={queryClient}>
        <ConfirmProvider>
          <App initialInviteCode={initialInviteCode} />
        </ConfirmProvider>
      </QueryClientProvider>
    </ErrorBoundary>
  </StrictMode>,
)
