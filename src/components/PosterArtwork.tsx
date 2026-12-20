import { useState, type ReactNode } from 'react'
import type { ImgProps } from '../lib/api/images'

type ArtworkProps = {
  image: ImgProps | null
  className?: string
  eager?: boolean
  children: ReactNode
}

/** Missing, rejected and undecodable art all use the same fallback. Reset
 * failure with the source when a different item opens in place. */
export function DecorativeArtwork(props: ArtworkProps) {
  return <ArtworkSource key={props.image?.src} {...props} />
}

function ArtworkSource({ image, className, eager, children }: ArtworkProps) {
  const [failed, setFailed] = useState(false)
  if (!image || failed) return children
  return <img {...image} className={className} alt="" loading={eager ? 'eager' : 'lazy'}
    decoding="async" referrerPolicy="no-referrer" onError={() => setFailed(true)} />
}

type PosterProps = Omit<ArtworkProps, 'children'> & { title: string; fallbackClass: string }

export function PosterArtwork({ title, fallbackClass, ...props }: PosterProps) {
  return (
    <DecorativeArtwork {...props}>
      <div className={fallbackClass} aria-hidden="true">
        <span className="poster-fallback-title">{title}</span>
      </div>
    </DecorativeArtwork>
  )
}
