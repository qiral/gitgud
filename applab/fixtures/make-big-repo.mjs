// A repository the size of a work one, for the specs that look at speed:
// thousands of tracked files, a long history, a few hundred changes in the
// working tree (one of them a big file), and an ignored folder full of junk
// like node_modules. Built with `git fast-import`, so it takes seconds, and
// from fixed data, so two runs make the same repository.
//
//   node applab/fixtures/make-big-repo.mjs <dir>
//
// Sizes can be turned down for a quick local run: BIG_FILES, BIG_COMMITS.
import { execFileSync } from 'node:child_process'
import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const dir = process.argv[2]
if (!dir) throw new Error('usage: make-big-repo.mjs <dir>')

const FILES = Number(process.env.BIG_FILES ?? 8000)
const COMMITS = Number(process.env.BIG_COMMITS ?? 1500)
const CHANGED = 250
const UNTRACKED = 60
const IGNORED = 3000
const BIG_LINES = 20000

const git = (...args) =>
  execFileSync('git', args, { cwd: dir, stdio: ['ignore', 'pipe', 'inherit'] })

rmSync(dir, { recursive: true, force: true })
mkdirSync(dir, { recursive: true })
git('init', '-q', '-b', 'main')
for (const [k, v] of [
  ['user.name', 'App Lab'],
  ['user.email', 'applab@example.com'],
  ['commit.gpgsign', 'false'],
  ['core.hooksPath', 'no-hooks'],
  ['core.autocrlf', 'false'],
]) {
  git('config', k, v)
}

// A small, fixed random: the same repository on every machine.
let seed = 42
const rand = (n) => {
  seed = (seed * 1103515245 + 12345) % 2147483648
  return seed % n
}

const path = (i) => `src/m${i % 40}/p${Math.floor(i / 40) % 25}/file${i}.ts`
const content = (i, rev) =>
  Array.from(
    { length: 30 + (i % 50) },
    (_, l) =>
      `export const v${i}_${l} = ${(i * 31 + l * 7 + rev) % 1000} // line ${l}`,
  ).join('\n') + '\n'

const parts = []
let mark = 0
const data = (s) => {
  parts.push(`data ${Buffer.byteLength(s)}\n${s}\n`)
}
const commit = (subject, time, files) => {
  mark += 1
  parts.push(
    `commit refs/heads/main\nmark :${mark}\n` +
      `author App Lab <applab@example.com> ${time} +0000\n` +
      `committer App Lab <applab@example.com> ${time} +0000\n`,
  )
  data(subject)
  if (mark > 1) parts.push(`from :${mark - 1}\n`)
  for (const [p, text] of files) {
    parts.push(`M 100644 inline ${p}\n`)
    data(text)
  }
}

const start = 1700000000
const big = (rev) =>
  Array.from(
    { length: BIG_LINES },
    (_, l) => `row ${l}: ${(l * 13 + rev) % 97} ${'x'.repeat(l % 40)}`,
  ).join('\n') + '\n'

commit('import the project', start, [
  ['.gitignore', 'node_modules/\nbuild/\n'],
  ['README.md', '# Big fixture\n'],
  ['data/big.txt', big(0)],
  ...Array.from({ length: FILES }, (_, i) => [path(i), content(i, 0)]),
])
for (let c = 1; c < COMMITS; c++) {
  const files = Array.from({ length: 1 + rand(4) }, () => {
    const i = rand(FILES)
    return [path(i), content(i, c)]
  })
  commit(`change ${c}: touch ${files.length} files`, start + c * 600, files)
}
// A side branch, so the graph has more than one line.
parts.push(`reset refs/heads/feature/side\nfrom :${mark - 50}\n`)

execFileSync('git', ['fast-import', '--quiet'], {
  cwd: dir,
  input: parts.join(''),
  maxBuffer: 1 << 30,
})
git('reset', '-q', '--hard', 'main')

// The working tree a busy person leaves behind.
for (let n = 0; n < CHANGED; n++) {
  const i = (n * 37) % FILES
  writeFileSync(join(dir, path(i)), content(i, 99999))
}
writeFileSync(join(dir, 'data/big.txt'), big(5))
for (let n = 0; n < UNTRACKED; n++) {
  mkdirSync(join(dir, 'new'), { recursive: true })
  writeFileSync(join(dir, `new/untracked${n}.ts`), `export const u = ${n}\n`)
}
for (let n = 0; n < IGNORED; n++) {
  const d = join(dir, `node_modules/pkg${n % 100}`)
  mkdirSync(d, { recursive: true })
  writeFileSync(join(d, `f${n}.js`), `module.exports = ${n}\n`)
}

console.log(
  `big fixture: ${FILES} files, ${COMMITS} commits, ${CHANGED + 1} changed, in ${dir}`,
)
