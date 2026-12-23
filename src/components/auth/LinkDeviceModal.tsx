import { useEffect, useRef, useState, type FormEvent } from 'react'
import { claimDeviceLink, inspectDeviceLink, type PendingDevice } from '../../lib/api/deviceLink'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import './LinkDeviceModal.css'

// Claims a TV/phone pairing code for the signed-in member. Opened automatically
// when the app is entered via `#/link/CODE` (the QR the device displays), and
// from the user menu for hand-typed codes. Either way the member sees what is
// asking before anything is linked: anyone can send a link, and the device it
// names gets the member's account.
const bare = (code: string) => code.replace(/[\s-]/g, '').toUpperCase()
const isFullCode = (code: string) => bare(code).length === 8

const ago = (secs: number) => (secs < 60 ? 'less than a minute ago' : `${Math.floor(secs / 60)} min ago`)

export function LinkDeviceModal({
  initialCode,
  isAdmin = false,
  onClose,
}: {
  initialCode: string
  isAdmin?: boolean
  onClose: () => void
}) {
  const [code, setCode] = useState(initialCode)
  const [pending, setPending] = useState<{ device: PendingDevice | null } | null>(null)
  // The code as the member typed it off the device, when one tap is not enough.
  const [typed, setTyped] = useState('')
  const [allowAdmin, setAllowAdmin] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [done, setDone] = useState<string | null>(null)
  const ref = useModalA11y<HTMLDivElement>(onClose)

  // A code that came with the page, for a device not known to be on this
  // network, may be someone else's: have it read off the device's screen.
  const opened = isFullCode(initialCode) && bare(code) === bare(initialCode)
  const near = pending?.device?.same_network
  const mustType = opened && near !== undefined && near !== 'yes'

  const run = async (step: () => Promise<void>) => {
    setBusy(true)
    setError(null)
    try {
      await step()
    } catch (err) {
      setPending(null)
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }
  const inspect = () => run(async () => setPending({ device: await inspectDeviceLink(code) }))
  const claim = () => run(async () => setDone((await claimDeviceLink(code, !opened || mustType, isAdmin && allowAdmin)).device_name))

  const submit = (e: FormEvent) => {
    e.preventDefault()
    void (pending ? claim() : inspect())
  }

  // A scanned code is looked up at once; linking still takes a tap.
  const looked = useRef(false)
  useEffect(() => {
    if (looked.current || !isFullCode(initialCode)) return
    looked.current = true
    void inspect()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [initialCode])

  return (
    <div ref={ref} className="link-device" role="dialog" aria-modal="true" aria-labelledby="link-device-title" tabIndex={-1}>
      <form className="link-device__panel" onSubmit={submit}>
        <p className="link-device__eyebrow">Link a device</p>
        <h2 id="link-device-title">
          {done ? 'Linked' : pending ? 'Sign in this device as you?' : 'Enter the code on your TV or phone'}
        </h2>
        {done ? (
          <p className="link-device__body">{done} is signed in as you. You can close this.</p>
        ) : pending ? (
          <>
            {pending.device && (
              <p className="link-device__body">
                It calls itself “{pending.device.device_name}” ({pending.device.device_platform}) and asked{' '}
                {ago(pending.device.age_secs)}.
              </p>
            )}
            <p className="link-device__body">
              {mustType ? (
                <>
                  {near === 'no'
                    ? 'It is on a different network from you. '
                    : 'We can’t tell whether it is on your network. '}
                  If it is your own TV or phone, type the code on its screen. That device gets to use your account.
                </>
              ) : (
                <>
                  Only link it if code <strong>{code}</strong> is on your own TV or phone right now. That device gets to use
                  your account.
                </>
              )}
            </p>
            {mustType && (
              <input
                className="link-device__input"
                value={typed}
                onChange={(e) => setTyped(e.target.value.toUpperCase())}
                maxLength={9}
                autoFocus
                autoComplete="off"
                spellCheck={false}
                aria-label="Code on the device"
              />
            )}
            {isAdmin && (
              <label className="link-device__check">
                <input type="checkbox" checked={allowAdmin} onChange={(e) => setAllowAdmin(e.target.checked)} />
                Also allow admin controls on this device
              </label>
            )}
          </>
        ) : (
          <input
            className="link-device__input"
            value={code}
            onChange={(e) => setCode(e.target.value.toUpperCase())}
            placeholder="ABCD2345"
            maxLength={9}
            autoFocus
            autoComplete="one-time-code"
            spellCheck={false}
            aria-label="Device code"
          />
        )}
        {error && <p className="link-device__error" role="alert">{error}</p>}
        <div className="link-device__actions">
          <button type="button" className="link-device__btn" onClick={onClose}>{done ? 'Done' : 'Cancel'}</button>
          {!done && (
            <button type="submit" className="link-device__btn link-device__btn--primary" disabled={busy || !isFullCode(code) || (mustType && bare(typed) !== bare(code))}>
              {pending ? (busy ? 'Linking…' : 'Link device') : busy ? 'Checking…' : 'Continue'}
            </button>
          )}
        </div>
      </form>
    </div>
  )
}
