// The 10-foot type floor: nothing renders under 24 px at 1080p.
//
// TV mode sets the root font size to 1.25vw (24 px at 1920 wide, 16 px at
// 1280) and lifts the type tokens, which covers every rule written against
// the scale. The stylesheets also carry literal sub-1rem sizes; this raises
// those to the floor. The same pure rule runs in two places:
//   - at runtime over document.styleSheets, for `?tv=1` on the regular build
//     (lazy route chunks included), and
//   - at build time over the CSS of `npm run build:tv`, because a packaged
//     app loaded from file:// may not read its own cssRules.

import { flooredFontShorthand, flooredFontSize } from './fontFloorRule'

const done = new WeakSet<CSSStyleSheet>()

function floorRules(rules: CSSRuleList) {
  for (let i = 0; i < rules.length; i++) {
    const rule = rules[i] as CSSRule & { style?: CSSStyleDeclaration; cssRules?: CSSRuleList }
    const size = rule.style?.fontSize
    if (size) {
      const next = flooredFontSize(size)
      if (next) rule.style!.setProperty('font-size', next, rule.style!.getPropertyPriority('font-size'))
    }
    // A shorthand that mixes a literal size with var() has no longhand value.
    const shorthand = !size && rule.style ? rule.style.getPropertyValue('font') : ''
    if (shorthand) {
      const next = flooredFontShorthand(shorthand)
      if (next) rule.style!.setProperty('font', next, rule.style!.getPropertyPriority('font'))
    }
    if (rule.cssRules) floorRules(rule.cssRules)
  }
}

function scan() {
  for (let i = 0; i < document.styleSheets.length; i++) {
    const sheet = document.styleSheets[i]
    if (done.has(sheet)) continue
    try {
      floorRules(sheet.cssRules)
      done.add(sheet)
    } catch {
      /* cross-origin sheet (web fonts) or not loaded yet */
    }
  }
}

export function installFontFloor() {
  scan()
  let timer = 0
  const later = () => {
    window.clearTimeout(timer)
    scan()
    // A <link> has no sheet until it loads; look again shortly after.
    timer = window.setTimeout(scan, 400)
  }
  new MutationObserver(later).observe(document.head, { childList: true, subtree: true, characterData: true })
  window.addEventListener('load', later)
  // A screen's own stylesheet may take longer than that to arrive. Its load
  // event does not bubble, and never reaches the window.
  document.addEventListener('load', later, true)
}
