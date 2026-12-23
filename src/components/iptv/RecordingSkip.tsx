import { useEffect, useState } from 'react'
import { dvrApi, type RecordingMarker } from '../../lib/api/dvr'

const LABEL: Record<RecordingMarker['type'], string> = {
  ad: 'Skip Ads',
  intro: 'Skip Intro',
  recap: 'Skip Recap',
  credits: 'Skip Credits',
}

/** The marker under the playhead, if the player can jump to its end. A raw .ts
 *  has no seek index, so only a position already in the buffer is reachable;
 *  until it is, there is no button rather than one that stalls. */
function reachableMarker(video: HTMLVideoElement, markers: readonly RecordingMarker[]): RecordingMarker | null {
  const at = video.currentTime
  const marker = markers.find((m) => m.startSecs <= at && at < m.endSecs)
  if (!marker) return null
  for (let i = 0; i < video.buffered.length; i += 1) {
    if (video.buffered.start(i) <= marker.endSecs && marker.endSecs < video.buffered.end(i)) return marker
  }
  return null
}

function seek(video: HTMLVideoElement, secs: number) {
  video.currentTime = secs
}

/** Skip Ads for a DVR recording. Never skips by itself, never touches the file. */
export function RecordingSkip({ video, recordingId }: { video: HTMLVideoElement | null; recordingId: string }) {
  const [markers, setMarkers] = useState<RecordingMarker[]>([])
  const [active, setActive] = useState<RecordingMarker | null>(null)

  useEffect(() => {
    let live = true
    dvrApi.markers(recordingId).then(
      (items) => {
        if (live) setMarkers(items)
      },
      // No markers (or a server without the route) just means no Skip button.
      () => undefined,
    )
    return () => {
      live = false
    }
  }, [recordingId])

  useEffect(() => {
    if (!video || markers.length === 0) return undefined
    const update = () => setActive(reachableMarker(video, markers))
    const events = ['timeupdate', 'progress', 'seeked'] as const
    for (const e of events) video.addEventListener(e, update)
    update()
    return () => {
      for (const e of events) video.removeEventListener(e, update)
    }
  }, [video, markers])

  if (!video || !active) return null
  return (
    <button
      type="button"
      className="iptv-player-modal__skip"
      onClick={() => {
        seek(video, active.endSecs)
        setActive(null)
      }}
    >
      {LABEL[active.type]}
    </button>
  )
}
