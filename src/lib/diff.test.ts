import { describe, expect, it } from 'vitest'
import {
  diffLines,
  expandDiff,
  parseDiff,
  splitDiff,
  splitRows,
  unquotePath,
  wordDiff,
  wordHighlights,
  type Expanded,
} from './diff'

// The same new-file diff as NEW_FILE in src-tauri/src/patch.rs. The backend
// picks lines by their index in diff.split('\n'), so the indexes the
// frontend sends must line up with that test: 6, 7 and 8 are the additions.
const NEW_FILE = `diff --git a/n x.txt b/n x.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/n x.txt\t
@@ -0,0 +1,3 @@
+a
+b
+c
`

const MODIFIED = `diff --git a/f.txt b/f.txt
index 1111111..2222222 100644
--- a/f.txt
+++ b/f.txt
@@ -1,4 +1,4 @@
 one
-two
+TWO
 three
@@ -10,2 +10,3 @@ ten
 ten
+ten and a half
 eleven
\\ No newline at end of file
`

describe('parseDiff', () => {
  it('numbers lines the way the backend does', () => {
    const lines = parseDiff(NEW_FILE)
    const adds = lines.filter((l) => l.kind === 'add')
    expect(adds.map((l) => l.index)).toEqual([6, 7, 8])
    const raw = NEW_FILE.split('\n')
    for (const l of lines) expect(raw[l.index]).toContain(l.text)
  })

  it('tracks old and new line numbers per hunk', () => {
    const lines = parseDiff(MODIFIED)
    const byText = (t: string) => lines.find((l) => l.text === t)!
    expect(byText('two')).toMatchObject({ kind: 'remove', oldNo: 2, hunk: 0 })
    expect(byText('TWO')).toMatchObject({ kind: 'add', newNo: 2, hunk: 0 })
    expect(byText('three')).toMatchObject({ oldNo: 3, newNo: 3 })
    expect(byText('ten and a half')).toMatchObject({
      kind: 'add',
      newNo: 11,
      hunk: 1,
    })
  })

  it('keeps headers and markers as meta, and drops the trailing empty line', () => {
    const lines = parseDiff(MODIFIED)
    expect(lines.slice(0, 4).every((l) => l.kind === 'meta')).toBe(true)
    expect(lines.filter((l) => l.kind === 'hunk')).toHaveLength(2)
    expect(lines[lines.length - 1]).toMatchObject({
      kind: 'meta',
      text: '\\ No newline at end of file',
    })
  })
})

const COMMIT = `make the thing work

Longer explanation.

diff --git a/src/a.ts b/src/a.ts
index 1111111..2222222 100644
--- a/src/a.ts
+++ b/src/a.ts
@@ -1,2 +1,3 @@
 one
-two
+TWO
+three
diff --git a/new.txt b/new.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 4444444..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old name.md b/docs/new name.md
similarity 90%
rename from old name.md
rename to docs/new name.md
diff --git a/logo.png b/logo.png
index 5555555..6666666 100644
Binary files a/logo.png and b/logo.png differ
diff --git a/run.sh b/run.sh
old mode 100644
new mode 100755
diff --git "a/t\\303\\244st.txt" "b/t\\303\\244st.txt"
index 7777777..8888888 100644
--- "a/t\\303\\244st.txt"
+++ "b/t\\303\\244st.txt"
@@ -1 +1 @@
-a
+b
`

describe('splitDiff', () => {
  const { preamble, files } = splitDiff(COMMIT)

  it('keeps the commit message apart from the files', () => {
    expect(preamble).toBe('make the thing work\n\nLonger explanation.')
  })

  it('finds every file with its status and line counts', () => {
    expect(
      files.map((f) => [f.path, f.status, f.additions, f.deletions]),
    ).toEqual([
      ['src/a.ts', 'modified', 2, 1],
      ['new.txt', 'added', 1, 0],
      ['gone.txt', 'deleted', 0, 1],
      ['docs/new name.md', 'renamed', 0, 0],
      ['logo.png', 'modified', 0, 0],
      ['run.sh', 'modified', 0, 0],
      ['täst.txt', 'modified', 1, 1],
    ])
    expect(files[3].oldPath).toBe('old name.md')
    expect(files[4].binary).toBe(true)
  })

  it('gives each file its own patch', () => {
    expect(files[1].diff).toBe(
      'diff --git a/new.txt b/new.txt\nnew file mode 100644\nindex 0000000..3333333\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hello\n',
    )
    expect(
      parseDiff(files[0].diff).filter((l) => l.kind === 'add'),
    ).toHaveLength(2)
  })

  it('handles a patch without files', () => {
    expect(splitDiff('just a message\n')).toEqual({
      preamble: 'just a message\n',
      files: [],
    })
  })
})

describe('unquotePath', () => {
  it('decodes octal escapes as UTF-8', () => {
    expect(unquotePath('"t\\303\\244st.txt"')).toBe('täst.txt')
    expect(unquotePath('"a\\tb\\"c\\\\d"')).toBe('a\tb"c\\d')
    expect(unquotePath('plain.txt')).toBe('plain.txt')
  })
})

it('reads paths with spaces from the +++ line', () => {
  expect(splitDiff(NEW_FILE).files[0].path).toBe('n x.txt')
})

describe('diffLines', () => {
  it('marks what was removed and added, keeping shared lines', () => {
    expect(diffLines(['a', 'b', 'c'], ['a', 'x', 'c'])).toEqual([
      { kind: 'context', text: 'a' },
      { kind: 'remove', text: 'b' },
      { kind: 'add', text: 'x' },
      { kind: 'context', text: 'c' },
    ])
  })

  it('keeps what both share at the start and end', () => {
    expect(diffLines(['a', 'b', 'c', 'd'], ['a', 'c', 'd', 'e'])).toEqual([
      { kind: 'context', text: 'a' },
      { kind: 'remove', text: 'b' },
      { kind: 'context', text: 'c' },
      { kind: 'context', text: 'd' },
      { kind: 'add', text: 'e' },
    ])
    expect(diffLines(['a', 'a'], ['a'])).toEqual([
      { kind: 'context', text: 'a' },
      { kind: 'remove', text: 'a' },
    ])
  })

  it('handles an empty side', () => {
    expect(diffLines([], ['new'])).toEqual([{ kind: 'add', text: 'new' }])
    expect(diffLines(['old'], [])).toEqual([{ kind: 'remove', text: 'old' }])
  })
})

describe('wordDiff', () => {
  it('marks only the words that changed', () => {
    const [left, right] = wordDiff('let count = 1;', 'let total = 1;')!
    expect(left).toEqual([
      { text: 'let ', changed: false },
      { text: 'count', changed: true },
      { text: ' = 1;', changed: false },
    ])
    expect(right.filter((s) => s.changed).map((s) => s.text)).toEqual(['total'])
  })

  it('gives up on lines with little in common', () => {
    expect(wordDiff('alpha beta', 'gamma delta')).toBeNull()
    expect(wordDiff('two', 'TWO')).toBeNull()
  })
})

const CHANGE = `diff --git a/f b/f
--- a/f
+++ b/f
@@ -1,4 +1,4 @@
 keep
-const a = 1
-const b = 2
+const a = 10
+const b = 2 // two
+const c = 3
 end
`

describe('wordHighlights', () => {
  it('pairs the n-th removal of a block with its n-th addition', () => {
    const lines = parseDiff(CHANGE)
    const marks = wordHighlights(lines)
    const at = (text: string) =>
      marks.get(lines.find((l) => l.text === text)!.index)
    expect(at('const a = 1')?.find((s) => s.changed)?.text).toBe('1')
    expect(at('const a = 10')?.find((s) => s.changed)?.text).toBe('10')
    expect(at('const b = 2 // two')?.find((s) => s.changed)?.text).toBe(
      ' // two',
    )
    // Nothing to pair the extra addition with.
    expect(at('const c = 3')).toBeUndefined()
  })

  it('stays quick on a big file where every line changed', () => {
    // Like a long Markdown file whose line endings changed on Windows.
    const text = (i: number, word: string) =>
      `line ${i} ` +
      Array.from({ length: 60 }, (_, j) => `${word}${j}`).join(' ')
    const n = 5000
    const lines = parseDiff(
      [
        'diff --git a/x.md b/x.md',
        '--- a/x.md',
        '+++ b/x.md',
        `@@ -1,${n} +1,${n} @@`,
        ...Array.from({ length: n }, (_, i) => `-${text(i, 'w')}`),
        ...Array.from({ length: n }, (_, i) => `+${text(i, 'w')}\r`),
      ].join('\n'),
    )
    const started = performance.now()
    const marks = wordHighlights(lines)
    expect(performance.now() - started).toBeLessThan(500)
    expect(marks.size).toBe(2 * n)
  })

  it('stops comparing once a diff of rewritten lines gets too costly', () => {
    const n = 2000
    const words = (i: number, w: string) =>
      Array.from({ length: 100 }, (_, j) => (j % 2 ? `${w}${i}` : 'same')).join(
        ' ',
      )
    const lines = parseDiff(
      [
        '@@ -1,1 +1,1 @@',
        ...Array.from({ length: n }, (_, i) => `-${words(i, 'a')}`),
        ...Array.from({ length: n }, (_, i) => `+${words(i, 'b')}`),
      ].join('\n'),
    )
    const started = performance.now()
    const marks = wordHighlights(lines)
    expect(performance.now() - started).toBeLessThan(500)
    expect(marks.size).toBeGreaterThan(0)
    expect(marks.size).toBeLessThan(2 * n)
  })
})

describe('splitRows', () => {
  it('puts removals next to the additions that replaced them', () => {
    const rows = splitRows(parseDiff(CHANGE))
    const shape = rows.map((r) =>
      r.kind === 'full'
        ? r.line.kind
        : [r.left?.text ?? null, r.right?.text ?? null],
    )
    expect(shape.slice(-5)).toEqual([
      ['keep', 'keep'],
      ['const a = 1', 'const a = 10'],
      ['const b = 2', 'const b = 2 // two'],
      [null, 'const c = 3'],
      ['end', 'end'],
    ])
    expect(shape).toContain('hunk')
  })
})

describe('expandDiff', () => {
  const FILE = Array.from({ length: 20 }, (_, i) => `l${i + 1}`)
  FILE[4] = 'FIVE'
  FILE.splice(14, 0, 'new')
  const text = FILE.join('\n') + '\n'
  const lines = parseDiff(
    [
      'diff --git a/f b/f',
      '--- a/f',
      '+++ b/f',
      '@@ -4,3 +4,3 @@',
      ' l4',
      '-l5',
      '+FIVE',
      ' l6',
      '@@ -14,2 +14,3 @@',
      ' l14',
      '+new',
      ' l15',
      '',
    ].join('\n'),
  )
  const shown = (file: string | null, expanded: Expanded) =>
    expandDiff(lines, file, expanded)
      .filter((l) => l.kind !== 'meta')
      .map((l) =>
        l.kind === 'hunk'
          ? `@${l.gap!.id}${l.gap!.canDown ? ' down' : ''}${l.gap!.canUp ? ' up' : ''}`
          : `${l.oldNo ?? ''}:${l.newNo ?? ''} ${l.text}`,
      )
  const FIRST = ['4:4 l4', '5: l5', ':5 FIVE', '6:6 l6']
  const SECOND = ['14:14 l14', ':15 new', '15:16 l15']

  it('offers what is hidden before the file is loaded', () => {
    expect(shown(null, {})).toEqual([
      '@0 up',
      ...FIRST,
      '@1 down up',
      ...SECOND,
      '@2 down',
    ])
  })

  it('shows lines from either end of a gap', () => {
    expect(shown(text, { 1: { down: 2, up: 1 } })).toEqual([
      '@0 up',
      ...FIRST,
      '7:7 l7',
      '8:8 l8',
      '@1 down up',
      '13:13 l13',
      ...SECOND,
      '@2 down',
    ])
  })

  it('stops at the ends of the gap and of the file', () => {
    const all = shown(text, {
      0: { down: 0, up: 20 },
      1: { down: 4, up: 20 },
      2: { down: 20, up: 0 },
    })
    expect(all.filter((l) => l.startsWith('@'))).toEqual(['@0', '@1'])
    expect(all.filter((l) => !l.startsWith('@'))).toHaveLength(22)
    expect(all[all.length - 1]).toBe('20:21 l20')
    const keys = expandDiff(lines, text, { 1: { down: 4, up: 20 } }).map(
      (l) => l.index,
    )
    expect(new Set(keys).size).toBe(keys.length)
  })

  it('leaves the diff alone when the file is another one', () => {
    expect(expandDiff(lines, 'other\n', {})).toBe(lines)
  })

  it('has nothing to show around a new file', () => {
    const added = parseDiff(
      'diff --git a/f b/f\nnew file mode 100644\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n+a\n',
    )
    expect(expandDiff(added, null, {})).toBe(added)
  })
})
