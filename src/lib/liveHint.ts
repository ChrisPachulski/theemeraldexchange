import { post } from './api/iptv'

/**
 * Tell the server the viewer is likely to open this live channel (they rest on
 * it), so it can start tuning early. Best effort: a failure changes nothing.
 *
 * NOT CALLED YET: the iptv service has no route for it. The path below is the
 * one proposed for it; once it exists, call this from EpgGuide's onActivate and
 * the channel cards after a short rest, as GuidePreview does.
 */
export function hintLikelyWatch(streamId: number): void {
  void post(`/stream/live/${streamId}/hint`).catch(() => undefined)
}
