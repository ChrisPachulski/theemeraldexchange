export const RECEIVER_SDK_URL: string
export const SENDER_SDK_URL: string
export type CastPort = { post(message: unknown): void; on(listener: (message: never) => void): void }
export type FakeTrack = { trackId: number; language: string | null; name: string | null }
export type FakeDevice = {
  started: unknown
  interceptors: Record<string, (data: unknown) => unknown>
  loads: Array<{ media: { contentId: string; metadata?: { title?: string }; streamType?: string; customData: Record<string, unknown> & { grant: Record<string, unknown> & { url: string } } } }>
  audio: FakeTrack[]
  text: FakeTrack[]
  activeAudio: number | null
  activeText: number[]
  capable: boolean
  media: { contentUrl?: string; duration?: number } | null
  state: string
  time: number
  volume: number
  muted: boolean
  end(reason: 'FINISHED' | 'ERROR' | 'CANCELLED'): void
  shutdown(): void
}
export type SenderHooks = { pick: string; devices: boolean; options?: { receiverApplicationId: string; autoJoinPolicy: string }; setDevices(on: boolean): void }
export function installReceiverSdk(g: object, port: CastPort): void
export function installSenderSdk(g: object, port: CastPort, name?: string): void
