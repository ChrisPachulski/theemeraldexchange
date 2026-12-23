import { useState, type FormEvent } from 'react'
import { tunerError, type TunerDevice, type TunerStatus } from '../../lib/api/tuners'
import {
  useAddTuner,
  useDiscoverTuners,
  useRemoveTuner,
  useSetTunerChannel,
  useTunerLineup,
  useTuners,
  useTunerScan,
} from '../../lib/hooks/useTuners'
import { useModalA11y } from '../../lib/hooks/useModalA11y'
import { useConfirm } from '../confirm/useConfirm'

const plural = (n: number, one: string) => `${n} ${one}${n === 1 ? '' : 's'}`

// Admin setup for antenna TV: the network tuners the server knows, what each is
// doing now, a channel scan, and which channels the guide lists. Opened from
// the account menu, next to the other household settings.
export function AntennaSettings({ onClose }: { onClose: () => void }) {
  const modalRef = useModalA11y<HTMLDivElement>(onClose)
  const tuners = useTuners()
  const devices = tuners.data?.devices ?? []

  return (
    <div ref={modalRef} className="iptv-conn-modal" role="dialog" aria-modal="true" aria-label="Antenna TV" tabIndex={-1}>
      <div className="iptv-conn-modal__panel">
        <header className="iptv-conn-modal__header">
          <h2>Antenna TV</h2>
          <button type="button" className="iptv-conn-modal__close" onClick={onClose} aria-label="Close">
            ×
          </button>
        </header>
        <div className="dvr-sheet antenna">
          {tuners.isLoading ? (
            <p role="status">Looking up tuners…</p>
          ) : tuners.error && !tuners.data ? (
            <div role="alert">
              <p>Couldn’t load the tuners.</p>
              <button type="button" className="iptv-tab__retry" onClick={() => void tuners.refetch()}>
                Retry
              </button>
            </div>
          ) : devices.length === 0 ? (
            <p>No tuner yet. Plug an HDHomeRun into your antenna and your router, then choose Find tuners.</p>
          ) : (
            devices.map((d) => <Device key={d.deviceId} device={d} />)
          )}
          {tuners.data && <AddTuner searches={tuners.data.discover} />}
        </div>
      </div>
    </div>
  )
}

function AddTuner({ searches }: { searches: boolean }) {
  const discover = useDiscoverTuners()
  const add = useAddTuner()
  const [host, setHost] = useState('')
  const busy = discover.isPending || add.isPending

  const submit = (e: FormEvent) => {
    e.preventDefault()
    discover.reset()
    add.mutate(host.trim(), { onSuccess: () => setHost('') })
  }
  const found = discover.data?.found.length
  const error = discover.error ?? add.error
  const message = discover.isPending
    ? 'Looking for tuners…'
    : add.isPending
      ? 'Connecting…'
      : add.data
        ? `Added ${add.data.name ?? 'the tuner'}.`
        : found == null
          ? null
          : found > 0
            ? `Found ${plural(found, 'tuner')}.`
            : searches
              ? 'No tuner answered. Check that it is on and on the same network, or add it by address.'
              : 'This server doesn’t search the network by itself. Add the tuner by its address.'

  return (
    <section className="antenna__add" aria-label="Add a tuner">
      <button
        type="button"
        className="dvr-btn"
        disabled={busy}
        onClick={() => {
          add.reset()
          discover.mutate()
        }}
      >
        Find tuners
      </button>
      <form onSubmit={submit}>
        <input
          className="antenna__address"
          aria-label="Tuner address"
          placeholder="Tuner address"
          value={host}
          autoComplete="off"
          autoCapitalize="none"
          spellCheck={false}
          onChange={(e) => setHost(e.target.value)}
        />
        <button type="submit" className="dvr-btn" disabled={busy || !host.trim()}>
          Add by address
        </button>
      </form>
      <p className="dvr-sheet__note" role="status">
        {message}
      </p>
      {error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {tunerError(error)}
        </p>
      )}
    </section>
  )
}

function Device({ device }: { device: TunerDevice }) {
  const name = device.name ?? 'Tuner'
  return (
    <section className="antenna__device" aria-label={name}>
      <header className="antenna__head">
        <h3 className="dvr-sheet__title">{name}</h3>
        <p className="dvr-sheet__time">
          {[device.model, plural(device.tunerCount, 'tuner')].filter(Boolean).join(' -- ')}
        </p>
      </header>
      {device.online ? (
        <ul className="antenna__tuners">
          {device.tuners.map((t) => (
            <Tuner key={t.resource} tuner={t} />
          ))}
        </ul>
      ) : (
        <p className="dvr-conflict__why">Not answering right now. Check its power and network cable.</p>
      )}
      <Scan device={device} />
      <Channels device={device} />
      <Remove device={device} name={name} />
    </section>
  )
}

function Remove({ device, name }: { device: TunerDevice; name: string }) {
  const remove = useRemoveTuner()
  const confirm = useConfirm()
  const ask = () =>
    confirm({
      title: `Remove ${name}?`,
      body: 'Its channels leave the guide, and recordings scheduled on it won’t happen. Finished recordings stay.',
      confirmLabel: 'Remove tuner',
      onConfirm: () =>
        remove.mutateAsync(device.deviceId).then(
          () => undefined,
          (err: unknown) => {
            throw new Error(tunerError(err))
          },
        ),
    })

  return (
    <div className="dvr-actions">
      <button type="button" className="dvr-btn dvr-btn--danger" onClick={ask}>
        Remove tuner
      </button>
    </div>
  )
}

/** "tuner0" is the first tuner. */
function tunerName(resource: string): string {
  const n = /^tuner(\d+)$/.exec(resource)?.[1]
  return n == null ? resource : `Tuner ${Number(n) + 1}`
}

function Tuner({ tuner }: { tuner: TunerStatus }) {
  const tuned = [tuner.channel, tuner.name].filter(Boolean).join(' ')
  return (
    <li className="antenna__tuner">
      <span className="antenna__label">{tunerName(tuner.resource)}</span>
      <span className="antenna__tuned">{tuned || (tuner.inUse ? 'In use' : 'Idle')}</span>
      {tuner.signalStrength != null && (
        <span className="antenna__signal">
          <span className="antenna__bar" aria-hidden="true">
            <span style={{ width: `${tuner.signalStrength}%` }} />
          </span>
          Signal {tuner.signalStrength}%{tuner.signalQuality != null && `, quality ${tuner.signalQuality}%`}
        </span>
      )}
    </li>
  )
}

function Scan({ device }: { device: TunerDevice }) {
  const { status, start, finish, scanning } = useTunerScan(device.deviceId)
  const [picked, setPicked] = useState<string | null>(null)
  const sources = status.data?.sourceList ?? []
  const source = picked ?? status.data?.source ?? sources[0]
  const percent = status.data?.progress ?? 0
  const error = start.error ?? finish.error

  return (
    <div className="antenna__scan">
      {scanning ? (
        <>
          <div
            className="antenna__progress"
            role="progressbar"
            aria-label="Channel scan"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent}
          >
            <span style={{ width: `${percent}%` }} />
          </div>
          <p className="dvr-sheet__note">
            Scanning, {percent}% -- {plural(status.data?.found ?? 0, 'channel')} found
          </p>
        </>
      ) : (
        <div className="dvr-actions">
          <button
            type="button"
            className="dvr-btn"
            disabled={!device.online || !status.data?.possible || start.isPending || finish.isPending}
            onClick={() => {
              finish.reset()
              start.mutate(source)
            }}
          >
            {finish.isPending ? 'Saving channels…' : 'Scan for channels'}
          </button>
          {sources.length > 1 && (
            <label className="dvr-field dvr-field--inline">
              <span>From</span>
              <select value={source} onChange={(e) => setPicked(e.target.value)}>
                {sources.map((s) => (
                  <option key={s}>{s}</option>
                ))}
              </select>
            </label>
          )}
          {finish.data && (
            <span className="dvr-sheet__note dvr-sheet__note--ok" role="status">
              Scan finished: {plural(finish.data.channels.length, 'channel')}.
            </span>
          )}
        </div>
      )}
      {error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {tunerError(error)}
        </p>
      )}
    </div>
  )
}

function Channels({ device }: { device: TunerDevice }) {
  const lineup = useTunerLineup(device.deviceId)
  const set = useSetTunerChannel(device.deviceId)
  const channels = lineup.data?.channels ?? []
  const encrypted = lineup.data?.skippedProtected ?? device.skippedProtected

  return (
    <div className="antenna__channels">
      {lineup.isLoading && <p role="status">Loading channels…</p>}
      {lineup.error && !lineup.data && (
        <div role="alert">
          <p>Couldn’t load the channels.</p>
          <button type="button" className="iptv-tab__retry" onClick={() => void lineup.refetch()}>
            Retry
          </button>
        </div>
      )}
      {lineup.data && channels.length === 0 && <p>No channels yet. Scan to find what your antenna receives.</p>}
      {channels.length > 0 && (
        <>
          <h4 className="dvr-heading">
            Channels in the guide{' '}
            <span className="dvr-heading__count">
              {channels.filter((c) => c.enabled).length}/{channels.length}
            </span>
          </h4>
          <ul>
            {channels.map((c) => (
              <li key={c.streamId}>
                <button
                  type="button"
                  className="antenna__channel"
                  role="switch"
                  aria-checked={c.enabled}
                  onClick={() => set.mutate({ streamId: c.streamId, enabled: !c.enabled })}
                >
                  <span className="antenna__number">{c.guideNumber}</span>
                  <span className="antenna__name">{c.name}</span>
                  {c.hd && <span className="dvr-tag">HD</span>}
                  {c.atsc3 && <span className="dvr-tag">ATSC 3.0</span>}
                  <span className="antenna__switch" aria-hidden="true" />
                </button>
              </li>
            ))}
          </ul>
        </>
      )}
      {set.error && (
        <p className="dvr-sheet__note dvr-sheet__note--error" role="alert">
          {tunerError(set.error)}
        </p>
      )}
      {encrypted > 0 && (
        <p className="dvr-sheet__note">
          {plural(encrypted, 'channel')} {encrypted === 1 ? 'was' : 'were'} left out because{' '}
          {encrypted === 1 ? 'it is' : 'they are'} encrypted and cannot be played.
        </p>
      )}
    </div>
  )
}
