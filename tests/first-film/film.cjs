// The browser half of run.sh: claim on screen, open Movies, play, watch it move.
const fs = require('node:fs')
const { chromium } = require('playwright')

const [url, code, start, shots] = process.argv.slice(2)
const chrome = process.env.CHROME || '/opt/google/chrome/chrome'

async function main() {
  const browser = await chromium.launch(fs.existsSync(chrome) ? { executablePath: chrome } : {})
  const page = await browser.newPage({ viewport: { width: 1200, height: 800 } })
  const shot = (name) => (shots ? page.screenshot({ path: `${shots}/${name}.png` }) : null)
  const stage = (what) =>
    console.log(`${((Date.now() - Number(start)) / 1000).toFixed(1).padStart(6)} s  ${what}`)
  try {
    stage('installer finished')
    await page.goto(url)
    await page.locator('#claim-code').fill(code)
    await page.locator('#claim-username').fill('Robin')
    await page.locator('#claim-password').fill('a long first passphrase')
    await page.locator('#claim-repeat').fill('a long first passphrase')
    await shot('1-claim')
    await page.locator('.claim button[type=submit]').click()
    await page.getByRole('button', { name: 'Movies', exact: true }).first().click()
    stage('owner claimed, Movies open')
    const film = page.getByRole('button', { name: /Night Harbor/ }).first()
    await film.waitFor({ timeout: 60_000 })
    await shot('2-movies')
    await film.click()
    // Moving: decoded pictures, and the clock past where it began.
    await page.waitForFunction(
      () => {
        const v = document.querySelector('video')
        return v && !v.paused && v.videoWidth > 0 && v.currentTime > 0.5
      },
      null,
      { timeout: 60_000 },
    )
    stage('the picture is moving')
    await shot('3-playing')
  } catch (e) {
    await shot('failed')
    console.log((await page.innerText('body')).slice(0, 800))
    throw e
  } finally {
    await browser.close()
  }
}

main().catch((e) => {
  console.error(`FAILED: ${e.message}`)
  process.exit(1)
})
