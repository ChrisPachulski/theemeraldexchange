import { useState, type FormEvent } from 'react'
import { Kraken } from '../atmosphere/Kraken'
import { passwordError, postJson, usernameError, PASSWORD_MIN, USERNAME_RULE } from '../../lib/auth'
import { requestSetupChecklist } from '../../lib/setupChecklistFlag'
import '../walkthrough/Walkthrough.css'
import './EmailSignIn.css'
import './ClaimServer.css'

// First-run screen for a server with no owner. The claim code is printed on
// the server's console and written to a file only its operator can read;
// entering it here with a name and password makes this person the owner.

function failureMessage(status: number, data: Record<string, unknown>, retryAfter: number | null): string {
  if (status === 429) {
    const minutes = Math.max(1, Math.ceil((retryAfter ?? 600) / 60))
    return `Too many wrong codes. Claiming is locked for ${minutes} ${minutes === 1 ? 'minute' : 'minutes'}, and the server has written a new code.`
  }
  if (status === 410) return 'This server already has an owner. Reload to sign in.'
  switch (data.error) {
    case 'invalid_code':
      return 'That code is not right. Read it again from the server and retry.'
    case 'code_expired':
      return 'That code has expired. The server has written a new one; read it again and retry.'
    case 'invalid_username':
      return `Pick a different name: ${USERNAME_RULE}.`
    case 'weak_password':
      return `Use a password of at least ${PASSWORD_MIN} characters.`
    case 'username_taken':
      return 'That name is taken. Pick another.'
    default:
      return 'The server could not finish the claim. Try again.'
  }
}

export function ClaimServer({ onClaimed }: { onClaimed?: () => void }) {
  const [code, setCode] = useState('')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [repeat, setRepeat] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    if (busy) return
    const invalid =
      (code.trim() ? null : 'Enter the claim code from the server.') ??
      usernameError(username) ??
      passwordError(password) ??
      (password === repeat ? null : 'The two passwords do not match.')
    if (invalid) {
      setError(invalid)
      return
    }
    setBusy(true)
    setError(null)
    try {
      const r = await postJson('/api/setup/claim', {
        code: code.trim(),
        username: username.trim(),
        password,
      })
      if (r.status === 200) {
        // The session cookie is set. Keep the setup checklist visible after reload.
        requestSetupChecklist()
        if (onClaimed) onClaimed()
        else window.location.assign('/')
        return
      }
      setError(failureMessage(r.status, r.data, r.retryAfter))
    } catch {
      setError('Could not reach the server. Check your connection and try again.')
    }
    setBusy(false)
  }

  const errorId = 'claim-error'
  return (
    <>
      <Kraken variant="kraken" />
      <main className="claim" role="main" aria-labelledby="claim-title">
        <form className="walkthrough__card claim__card" onSubmit={(e) => void submit(e)} noValidate>
          <p className="walkthrough__eyebrow">The Emerald Exchange</p>
          <h1 id="claim-title" className="walkthrough__title">
            Claim this server.
          </h1>
          <p className="walkthrough__caption">
            This server has no owner yet. It printed a one-time claim code on its console when it
            started, and saved it to the <code>claim-code</code> file in its data folder. Enter it
            here to become the owner.
          </p>
          <label className="email-signin__label" htmlFor="claim-code">
            Claim code
          </label>
          <input
            id="claim-code"
            className="email-signin__input email-signin__input--code"
            type="text"
            value={code}
            onChange={(e) => setCode(e.target.value.toUpperCase())}
            placeholder="XXXX-XXXX"
            autoComplete="off"
            autoCapitalize="characters"
            spellCheck={false}
            maxLength={24}
            autoFocus
            disabled={busy}
            aria-describedby={error ? errorId : undefined}
          />
          <label className="email-signin__label" htmlFor="claim-username">
            Your name
          </label>
          <input
            id="claim-username"
            className="email-signin__input"
            type="text"
            value={username}
            onChange={(e) => setUsername(e.target.value)}
            autoComplete="username"
            autoCapitalize="none"
            spellCheck={false}
            maxLength={32}
            disabled={busy}
          />
          <label className="email-signin__label" htmlFor="claim-password">
            Password
          </label>
          <input
            id="claim-password"
            className="email-signin__input"
            type="password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            autoComplete="new-password"
            disabled={busy}
          />
          <label className="email-signin__label" htmlFor="claim-repeat">
            Password again
          </label>
          <input
            id="claim-repeat"
            className="email-signin__input"
            type="password"
            value={repeat}
            onChange={(e) => setRepeat(e.target.value)}
            autoComplete="new-password"
            disabled={busy}
          />
          <p className="email-signin__help">
            You sign in with this name and password from now on. At least {PASSWORD_MIN} characters;
            there is no reset email, so keep it somewhere safe.
          </p>
          <button
            type="submit"
            className="walkthrough__signin-button walkthrough__signin-button--primary"
            disabled={busy}
          >
            {busy ? 'Claiming…' : 'Claim this server'}
          </button>
          {error && (
            <p id={errorId} className="walkthrough__signin-error" role="alert">
              {error}
            </p>
          )}
        </form>
      </main>
    </>
  )
}
