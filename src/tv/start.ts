import { queryClient } from '../lib/queryClient'
import { installAuthedImages } from './authedImage'
import { installFailureNotice } from './failures'
import { installFontFloor } from './fontFloor'
import { installRemote } from './remote'

/** Everything TV mode adds at runtime; loaded only when TV mode is on. */
export function startTv() {
  installFontFloor()
  installRemote()
  installFailureNotice(queryClient)
  installAuthedImages()
}
