import type { AntennaFields } from './api/iptv'

type Numbered = AntennaFields & { num: number }

/** From a network tuner, so it is received over the air. */
export const isAntenna = (c: AntennaFields): boolean => c.source === 'tuner'

/** The number a viewer knows the channel by: "5.1" on an antenna channel (its
 *  `num` is only a sort key), the provider's number otherwise. */
export const channelNumber = (c: Numbered): string => c.guide_number || (c.num ? String(c.num) : '')
