import { useState, type FormEvent } from 'react'
import {
  deniedMessage,
  passwordError,
  postJson,
  usernameError,
  PASSWORD_MIN,
  USERNAME_RULE,
} from '../../lib/auth'
import './EmailSignIn.css'

// Name and password sign-in for a server with local accounts (the owner who
// claimed it, and anyone they invited where no other sign-in is set up). With
// an invite attached the form creates the account; without one it signs in.

type Mode = 'signin' | 'create'

function failureMessage(status: number, data: Record<string, unknown>): string {
  if (status === 429) return 'Too many tries. Wait a minute, then try again.'
  if (status === 401) return 'That name and password do not match.'
  if (status === 409) return 'That name is taken. Pick another.'
  if (status === 403) return deniedMessage(data.reason)
  if (data.error === 'invalid_username') return `Pick a different name: ${USERNAME_RULE}.`
  if (data.error === 'weak_password') return `Use a password of at least ${PASSWORD_MIN} characters.`
  return "The sign-in didn't go through. Try again."
}

export function LocalSignIn({
  inviteCode,
  disabled,
  idPrefix,
}: {
  inviteCode?: string
  disabled?: boolean
  idPrefix: string
}) {
  const [open, setOpen] = useState(false)
  const [mode, setMode] = useState<Mode>(inviteCode ? 'create' : 'signin')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  // No invite, nothing to create an account with.
  const creating = mode === 'create' && Boolean(inviteCode)

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    if (busy) return
    const invalid = creating ? (usernameError(username) ?? passwordError(password)) : null
    if (invalid) {
      setError(invalid)
      return
    }
    setBusy(true)
    setError(null)
    try {
      const r = creating
        ? await postJson('/api/auth/local/signup', { inviteCode, username: username.trim(), password })
        : await postJson('/api/auth/local/login', { username: username.trim(), password })
      if (r.status === 200) {
        window.location.assign('/')
        return
      }
      setError(failureMessage(r.status, r.data))
    } catch {
      setError('Could not reach the server. Check your connection and try again.')
    }
    setBusy(false)
  }

  if (!open) {
    return (
      <button
        type="button"
        className="walkthrough__signin-button"
        onClick={() => setOpen(true)}
        disabled={disabled}
      >
        {inviteCode ? 'Create a name and password' : 'Sign in with a password'}
      </button>
    )
  }

  const nameId = `${idPrefix}-local-name`
  const passwordId = `${idPrefix}-local-password`
  const errorId = `${idPrefix}-local-error`
  return (
    <form
      className="email-signin"
      onSubmit={(e) => void submit(e)}
      aria-label={creating ? 'Create a name and password' : 'Sign in with a password'}
      noValidate
    >
      <label className="email-signin__label" htmlFor={nameId}>
        {creating ? 'Pick a name' : 'Your name'}
      </label>
      <input
        id={nameId}
        className="email-signin__input"
        type="text"
        autoComplete="username"
        autoCapitalize="none"
        spellCheck={false}
        maxLength={32}
        autoFocus
        value={username}
        onChange={(e) => setUsername(e.target.value)}
        disabled={busy || disabled}
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? errorId : undefined}
      />
      <label className="email-signin__label" htmlFor={passwordId}>
        {creating ? 'Pick a password' : 'Password'}
      </label>
      <input
        id={passwordId}
        className="email-signin__input"
        type="password"
        autoComplete={creating ? 'new-password' : 'current-password'}
        value={password}
        onChange={(e) => setPassword(e.target.value)}
        disabled={busy || disabled}
      />
      <button
        type="submit"
        className="walkthrough__signin-button"
        disabled={busy || disabled || !username.trim() || !password}
      >
        {busy ? 'Signing in…' : creating ? 'Create and sign in' : 'Sign in'}
      </button>
      {inviteCode && (
        <p className="email-signin__help">
          {creating ? 'Already made one? ' : 'First time here? '}
          <button
            type="button"
            className="email-signin__link"
            onClick={() => {
              setMode(creating ? 'signin' : 'create')
              setError(null)
            }}
            disabled={busy}
          >
            {creating ? 'sign in instead' : 'create a name and password'}
          </button>
        </p>
      )}
      {error && (
        <p id={errorId} className="walkthrough__signin-error" role="alert">
          {error}
        </p>
      )}
    </form>
  )
}
