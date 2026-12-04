// Open a repository through the UI and read it back off the screen.
//
// This is the first test in the repo that crosses the whole chain: a click in
// the window, the IPC, the Rust command, `git` on disk, and the answer
// rendered. The mocked e2e specs answer `log` and `branches` from a table;
// here the fixture repository is the only source for either.
import { execFileSync } from 'node:child_process'
import { button, launch, openFixture, repo, text } from '../lab.mjs'

const git = (...args) =>
  execFileSync('git', ['-C', repo, ...args], { encoding: 'utf8' }).trim()

const browser = await launch()
try {
  await openFixture(browser)

  // Commits: the fixture's subjects, straight from git, all of them on screen.
  // The toolbar can paint before the history does (git is slower on Windows).
  const subjects = git('log', '--format=%s', 'main').split('\n')
  let shown = ''
  await browser
    .waitUntil(
      async () => {
        shown = await text(browser)
        return subjects.every((s) => shown.includes(s))
      },
      { timeout: 15000 },
    )
    .catch(() => {})
  for (const subject of subjects) {
    if (!shown.includes(subject)) {
      throw new Error(`history is missing ${JSON.stringify(subject)}`)
    }
  }
  console.log(`  ok: ${subjects.length} commits from git rendered in the history`)

  // Branches: the menu lists what git lists.
  await (await button(browser, 'Current branch')).click()
  const filter = await browser.$('input[placeholder="Filter or create a branch"]')
  await filter.waitForDisplayed({ timeout: 30000 })

  // The dropdown is found from its filter input, not from a layout class that
  // changes with the toolbar's own styling. Every branch row is the first
  // button of its `li`, so a row's badge or menu icon never becomes its name.
  const rows = await browser.execute(() => {
    const filter = document.querySelector(
      'input[placeholder="Filter or create a branch"]',
    )
    const list = filter?.closest('div')?.querySelector('ul')
    return [...(list?.querySelectorAll('li > button:first-child') ?? [])].map(
      (b) => b.innerText.trim(),
    )
  })

  const names = git('branch', '--format=%(refname:short)').split('\n')
  for (const name of names) {
    if (!rows.includes(name)) {
      throw new Error(
        `the branch menu is missing ${JSON.stringify(name)}; it lists ${JSON.stringify(rows)}`,
      )
    }
  }
  console.log(`  ok: ${names.length} branches listed, matching git`)
} finally {
  await browser.deleteSession()
}
