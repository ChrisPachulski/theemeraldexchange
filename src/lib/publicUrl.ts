/** URL of a file in public/, relative to the build's base. The hosted build
 *  serves from `/`, so this is `/name` there; the TV build has a relative
 *  base (it loads from file:// or an app package), where `/name` would be
 *  the filesystem root. */
export function publicUrl(name: string): string {
  return import.meta.env.BASE_URL + name.replace(/^\//, '')
}
