// Clicking around a big repository, then leaving the app alone.
//
// Written for a slowdown seen only on Windows: after a few clicks the app
// kept working when nobody asked it to. The app runs with its trace on
// (src-tauri/src/trace.rs), and the trace is the measurement: what git ran
// after each click, how long the window froze, and above all whether git
// and refreshes go quiet once the clicking stops. A refresh that triggers
// the watcher that triggers a refresh never does, and that fails here.
//
// Timings are printed, not asserted: CI machines differ too much. The
// trace file stays in the lab's work folder (and in CI's artifacts).
import { execFileSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { launch, openFixture, repo } from '../lab.mjs'

const tracePath = process.env.GITGUD_TRACE
if (!tracePath || tracePath === '1') {
  throw new Error('run through the lab, which sets GITGUD_TRACE to a file')
}

execFileSync(
  'node',
  [
    fileURLToPath(new URL('../fixtures/make-big-repo.mjs', import.meta.url)),
    repo,
  ],
  { stdio: 'inherit' },
)

/** Trace lines as `{ ms, kind, what }`, from line `from` on. */
const lines = (from = 0) =>
  (existsSync(tracePath) ? readFileSync(tracePath, 'utf8') : '')
    .split('\n')
    .filter(Boolean)
    .slice(from)
    .map((l) => {
      const [ms, kind, ...rest] = l.split(' ')
      return { ms: Number(ms), kind, what: rest.join(' ') }
    })

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

/** Waits until the trace has had nothing new for `quiet` ms; how long it took. */
async function settle(quiet = 800, atMost = 30000) {
  const start = Date.now()
  let count = lines().length
  let still = Date.now()
  while (Date.now() - start < atMost) {
    await sleep(100)
    const now = lines().length
    if (now !== count) {
      count = now
      still = Date.now()
    } else if (Date.now() - still >= quiet) {
      return { took: still - start, settled: true }
    }
  }
  return { took: atMost, settled: false }
}

const took = (what) => Number(/^([\d.]+)ms/.exec(what)?.[1] ?? 0)

/** What one stretch of the trace holds. */
function sum(entries) {
  const git = entries.filter((e) => e.kind === 'git')
  const slowest = (kind) =>
    entries
      .filter((e) => e.kind === kind)
      .sort((a, b) => took(b.what) - took(a.what))[0]?.what ?? '-'
  return {
    git: git.length,
    gitMs: Math.round(git.reduce((t, e) => t + took(e.what), 0)),
    refreshes: entries.filter((e) => e.kind === 'ui.refresh').length,
    watch: entries.filter((e) => e.kind === 'watch').length,
    emits: entries.filter((e) => e.kind === 'emit').length,
    longest: Math.max(
      0,
      ...entries
        .filter((e) => e.kind === 'ui.longtask' || e.kind === 'ui.frame-gap')
        .map((e) => Number.parseInt(e.what)),
    ),
    slowestGit: slowest('git'),
    slowestInvoke: slowest('ui.invoke'),
  }
}

const report = []
async function step(name, act) {
  const from = lines().length
  const t0 = Date.now()
  await act()
  const acted = Date.now() - t0
  // Until the last thing the trace saw, not the quiet spell after it.
  const { took: busy, settled } = await settle()
  const s = sum(lines(from))
  const row = { step: name, ms: acted + busy, settled, ...s }
  report.push(row)
  console.log(
    `  ${name}: ${row.ms}ms${settled ? '' : ' (never went quiet)'}, ` +
      `${s.git} git runs (${s.gitMs}ms), ${s.refreshes} refreshes, ` +
      `longest freeze ${s.longest}ms; slowest git ${s.slowestGit}`,
  )
}

const browser = await launch()
try {
  await step('open the repository', () => openFixture(browser))

  const click = async (xpath) => {
    const el = await browser.$(xpath)
    await el.waitForDisplayed({ timeout: 30000 })
    await el.click()
  }
  const tab = (name) =>
    `//button[starts-with(normalize-space(.), ${JSON.stringify(name)})]`
  const row = (text) => `//li[contains(., ${JSON.stringify(text)})]`

  await step('Changes tab', () => click(tab('Changes')))
  for (const file of [
    'file0.ts',
    'file37.ts',
    'big.txt',
    'file74.ts',
    'file111.ts',
  ]) {
    await step(`file ${file}`, () => click(row(file)))
  }
  await step('History tab', () => click(tab('History')))
  for (const n of [1499, 1498, 1497, 1492, 1488]) {
    await step(`commit ${n}`, () =>
      click(`//*[contains(text(), "change ${n}:")]`),
    )
  }
  await step('back to Changes', () => click(tab('Changes')))
  await step('file big.txt again', () => click(row('big.txt')))

  // Hands off. Nothing changes on disk now, so nothing should run.
  const from = lines().length
  await sleep(10000)
  const idle = sum(lines(from))
  console.log(
    `  idle 10s: ${idle.git} git runs, ${idle.refreshes} refreshes, ` +
      `${idle.watch} watcher batches, ${idle.emits} repo-changed`,
  )
  for (const e of lines(from)
    .filter((e) => e.kind === 'watch')
    .slice(0, 5)) {
    console.log(`    watch: ${e.what}`)
  }

  if (idle.refreshes > 1 || idle.git > 10) {
    throw new Error(
      `the app kept working while left alone: ${idle.refreshes} refreshes and ` +
        `${idle.git} git runs in 10s; see ${tracePath}`,
    )
  }
  const stuck = report.filter((r) => !r.settled).map((r) => r.step)
  if (stuck.length) {
    throw new Error(
      `these never went quiet: ${stuck.join(', ')}; see ${tracePath}`,
    )
  }
  console.log('  ok: git and refreshes went quiet once the clicking stopped')
} finally {
  await browser.deleteSession()
}
