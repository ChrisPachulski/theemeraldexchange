import { useEffect, useRef, useState } from 'react'
import { signinLinkAddress, type MintedSigninLink } from '../../lib/api/signinLink'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import './LinkDeviceModal.css'
import './SigninLinkModal.css'

// Shows a freshly minted personal sign-in link: the address to type into the
// Emerald app on a TV, iPhone or iPad. Minting happens once when the modal
// opens (a new link replaces the member's previous one on the server). The
// address is shown only here; the server keeps a hash and never shows it again.
export function SigninLinkModal({
  mint,
  memberName,
  onClose,
}: {
  mint: () => Promise<MintedSigninLink>
  /** Set when an admin mints on a member's behalf. */
  memberName?: string
  onClose: () => void
}) {
  const [link, setLink] = useState<MintedSigninLink | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [copied, setCopied] = useState(false)
  const ref = useModalA11y<HTMLDivElement>(onClose)

  const run = async () => {
    setBusy(true)
    setError(null)
    try {
      setLink(await mint())
    } catch (e) {
      setError(e instanceof Error ? e.message : 'Could not make a sign-in link. Try again.')
    } finally {
      setBusy(false)
    }
  }

  // One mint per opening (StrictMode runs effects twice in development).
  const minted = useRef(false)
  useEffect(() => {
    if (minted.current) return
    minted.current = true
    void run()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  const address = link ? signinLinkAddress(link.url) : ''
  const expires = link
    ? new Date(link.expires_at * 1000).toLocaleString(undefined, {
        dateStyle: 'medium',
        timeStyle: 'short',
      })
    : ''
  const who = memberName ? `as ${memberName}` : 'as you'

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(address)
      setCopied(true)
    } catch {
      // Clipboard blocked: the address stays on screen to copy by hand.
      setCopied(false)
    }
  }

  return (
    <div
      ref={ref}
      className="link-device"
      role="dialog"
      aria-modal="true"
      aria-labelledby="signin-link-title"
      tabIndex={-1}
    >
      <div className="link-device__panel">
        <p className="link-device__eyebrow">TV sign-in link</p>
        <h2 id="signin-link-title">{memberName ? `Sign in as ${memberName}` : 'Sign in on your TV'}</h2>
        {link ? (
          <>
            <p className="link-device__body">
              In the Emerald app on an Apple TV, iPhone or iPad, type this as the server address.
            </p>
            <p className="signin-link__address" aria-label="Sign-in address">
              {address}
            </p>
            <p className="signin-link__expiry">Expires {expires}</p>
            <p className="link-device__body">
              It works once, and anyone who has it can sign in {who} until it is used.
            </p>
          </>
        ) : busy ? (
          <p className="link-device__body" role="status">
            Making a link…
          </p>
        ) : (
          error && (
            <p className="link-device__error" role="alert">
              {error}
            </p>
          )
        )}
        <div className="link-device__actions">
          {link && (
            <button type="button" className="link-device__btn link-device__btn--primary" onClick={() => void copy()}>
              {copied ? 'Copied' : 'Copy address'}
            </button>
          )}
          {!link && !busy && error && (
            <button type="button" className="link-device__btn" onClick={() => void run()}>
              Try again
            </button>
          )}
          <button type="button" className="link-device__btn" onClick={onClose}>
            {link ? 'Done' : 'Cancel'}
          </button>
        </div>
      </div>
    </div>
  )
}
