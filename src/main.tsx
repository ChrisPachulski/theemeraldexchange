import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { QueryClientProvider } from '@tanstack/react-query'
import { queryClient } from './lib/queryClient'
import { ConfirmProvider } from './components/confirm/ConfirmProvider'
import { ErrorBoundary } from './components/ErrorBoundary'
import { initTelemetryFromServer } from './lib/telemetry'
import { consumeInviteFragment } from './lib/inviteFragment'
import { consumeLinkFragment } from './lib/linkFragment'
import { consumeSigninLinkPath } from './lib/signinLinkPath'
import { SigninLinkNotice } from './components/auth/SigninLinkNotice'
import { setReduceMotion, storedReduceMotion } from './lib/reduceMotion'
import App from './App'
import './index.css'

// Invite fragments and `/tv/<CODE>` sign-in addresses are bearer secrets.
// Consume them before telemetry or React can observe the startup URL,
// including when the visitor is already signed in.
const signinLinkLanding = consumeSigninLinkPath()
const initialInviteCode = consumeInviteFragment()
consumeLinkFragment()
setReduceMotion(storedReduceMotion())

// Injected/build-time telemetry still initialises synchronously inside this
// call; a server-config fetch continues in the background without delaying UI.
void initTelemetryFromServer()

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ErrorBoundary>
      <QueryClientProvider client={queryClient}>
        <ConfirmProvider>
          {signinLinkLanding ? <SigninLinkNotice /> : <App initialInviteCode={initialInviteCode} />}
        </ConfirmProvider>
      </QueryClientProvider>
    </ErrorBoundary>
  </StrictMode>,
)
