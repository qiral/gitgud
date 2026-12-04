import { afterEach, describe, expect, it, vi } from 'vitest'
import { Profiler } from 'react'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { mockIPC } from '@tauri-apps/api/mocks'
import DiffView, { LARGE_DIFF } from './DiffView'
import { setDiffPref } from '../lib/diffPrefs'

const DIFF = `diff --git a/f.txt b/f.txt
index 1111111..2222222 100644
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
@@ -10,2 +10,3 @@
 ten
+ten and a half
 eleven
`

/** Clicks the line-number cell of the row showing `text`, like a user would. */
function clickLine(text: string, shift = false) {
  const row = screen.getByText(text).closest('tr')!
  fireEvent.click(row.querySelector('td')!, { shiftKey: shift })
}

/** Answers the native "Discard …?" dialog, which confirm() shows through
 *  the dialog plugin's message command. Returns whether it was asked. */
function answerConfirm(yes: boolean) {
  const asked = { value: false }
  mockIPC((cmd) => {
    if (cmd !== 'plugin:dialog|message') return
    asked.value = true
    return yes ? 'Ok' : 'Cancel'
  })
  return asked
}

function setup(staged = false) {
  const onApply = vi.fn().mockResolvedValue(true)
  render(<DiffView diff={DIFF} actions={{ staged, onApply }} />)
  return onApply
}

it('shows hidden lines from the file', async () => {
  const file = ['one', 'TWO', 'three', 'four', 'five', 'six', 'seven']
  file.push('eight', 'nine', 'ten', 'ten and a half', 'eleven', 'twelve')
  const loadFile = vi.fn().mockResolvedValue(file.join('\n') + '\n')
  const onApply = vi.fn().mockResolvedValue(true)
  render(
    <DiffView
      diff={DIFF}
      loadFile={loadFile}
      actions={{ staged: false, onApply }}
    />,
  )
  fireEvent.click(screen.getAllByTitle('Show more lines below')[1])
  expect(await screen.findByText('twelve')).toBeTruthy()
  fireEvent.click(screen.getAllByTitle('Show more lines below')[0])
  expect(await screen.findByText('nine')).toBeTruthy()
  expect(loadFile).toHaveBeenCalledTimes(1)
  // All shown, and lines still stage by their place in the diff.
  expect(screen.queryByTitle(/Show more lines/)).toBeNull()
  clickLine('ten and a half')
  fireEvent.click(screen.getByText('Stage lines'))
  await waitFor(() => expect(onApply).toHaveBeenCalledWith([11], 'stage'))
})

describe('DiffView', () => {
  it('stages the selected lines by their index in the diff text', async () => {
    const onApply = setup()
    clickLine('two')
    clickLine('ten and a half')
    expect(screen.getByText('2 lines selected')).toBeTruthy()
    fireEvent.click(screen.getByText('Stage lines'))
    await waitFor(() => expect(onApply).toHaveBeenCalled())
    const [lines, action] = onApply.mock.calls[0]
    expect(action).toBe('stage')
    expect([...lines].sort((a, b) => a - b)).toEqual([6, 11])
    // Applied lines are deselected.
    await waitFor(() => expect(screen.queryByText(/selected/)).toBeNull())
  })

  it('selects a range with shift, skipping context lines', () => {
    setup()
    clickLine('two')
    clickLine('ten and a half', true)
    expect(screen.getByText('3 lines selected')).toBeTruthy()
  })

  it('stages or discards a whole hunk', async () => {
    answerConfirm(true)
    const onApply = setup()
    fireEvent.click(screen.getAllByText('Stage hunk')[1])
    await waitFor(() => expect(onApply).toHaveBeenLastCalledWith([11], 'stage'))
    fireEvent.click(screen.getAllByText('Discard hunk')[0])
    await waitFor(() =>
      expect(onApply).toHaveBeenLastCalledWith([6, 7], 'discard'),
    )
  })

  it('does not discard when the confirmation is declined', async () => {
    const asked = answerConfirm(false)
    const onApply = setup()
    fireEvent.click(screen.getAllByText('Discard hunk')[0])
    await waitFor(() => expect(asked.value).toBe(true))
    expect(onApply).not.toHaveBeenCalled()
  })

  it('offers unstage instead of stage and discard for staged diffs', () => {
    setup(true)
    clickLine('TWO')
    expect(screen.getByText('Unstage lines')).toBeTruthy()
    expect(screen.queryByText('Discard lines')).toBeNull()
  })

  it('lets lines of new files be picked, but not binary files', () => {
    const newFile =
      'diff --git a/n b/n\nnew file mode 100644\n--- /dev/null\n+++ b/n\n@@ -0,0 +1 @@\n+hello\n'
    const onApply = vi.fn()
    const { rerender } = render(
      <DiffView diff={newFile} actions={{ staged: false, onApply }} />,
    )
    clickLine('hello')
    expect(screen.getByText('1 line selected')).toBeTruthy()

    const binary =
      'diff --git a/b b/b\nindex 1..2 100644\nBinary files a/b and b/b differ\n'
    rerender(<DiffView diff={binary} actions={{ staged: false, onApply }} />)
    expect(screen.queryByText(/Stage/)).toBeNull()
  })
})

describe('DiffView options', () => {
  afterEach(() => {
    setDiffPref('split', false)
    setDiffPref('ignoreWhitespace', false)
  })

  it('shows removals and additions side by side and still stages lines', async () => {
    setDiffPref('split', true)
    const onApply = setup()
    const row = screen.getByText('two').closest('tr')!
    // The old and new versions share one row.
    expect(row.textContent).toContain('TWO')
    clickLine('two')
    // The right half's line number cell selects the addition.
    fireEvent.click(row.querySelectorAll('td')[3])
    fireEvent.click(screen.getByText('Stage lines'))
    await waitFor(() => expect(onApply).toHaveBeenCalled())
    expect([...onApply.mock.calls[0][0]].sort((a, b) => a - b)).toEqual([6, 7])
  })

  it('highlights the changed words of a line', () => {
    render(
      <DiffView
        diff={
          'diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-let count = 1\n+let total = 1\n'
        }
      />,
    )
    expect(screen.getByText('count').className).toContain('bg-removed')
    expect(screen.getByText('total').className).toContain('bg-added')
  })

  it('pauses line staging while whitespace is ignored', () => {
    setDiffPref('ignoreWhitespace', true)
    setup()
    expect(screen.getByText(/can't be selected while whitespace/)).toBeTruthy()
    expect(screen.queryByText('Stage hunk')).toBeNull()
    fireEvent.click(screen.getByText('Show whitespace changes'))
    expect(screen.getAllByText('Stage hunk')).toHaveLength(2)
  })

  it('says so when only whitespace changed', () => {
    setDiffPref('ignoreWhitespace', true)
    render(<DiffView diff="" />)
    expect(screen.getByText('Only whitespace changed.')).toBeTruthy()
  })

  it('keeps split diffs inside the pane and wraps long lines', () => {
    setDiffPref('split', true)
    const long = 'x'.repeat(300)
    const { container } = render(
      <DiffView
        diff={`diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-${long}\n+${long}!\n`}
      />,
    )
    const table = container.querySelector('table')!
    expect(table.style.minWidth).toBe('')
    const codeCell = screen.getAllByText(long)[0].closest('td')!
    expect(codeCell.className).toContain('whitespace-pre-wrap')
  })

  it('leaves room for the longest line in big split diffs', () => {
    setDiffPref('split', true)
    const long = 'x'.repeat(300)
    const added = Array.from({ length: 1200 }, () => `+${long}`).join('\n')
    const { container } = render(
      <DiffView
        diff={`diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,1200 @@\n${added}\n`}
      />,
    )
    expect(container.querySelector('table')!.style.minWidth).toMatch(/60\dch/)
  })

  it('keeps hunk action buttons sticky so they stay reachable on wide diffs', () => {
    setup()
    const stageHunk = screen.getAllByText('Stage hunk')[0]
    expect(stageHunk.parentElement!.className).toContain('sticky')
    expect(stageHunk.parentElement!.className).toContain('right-2')
  })
})

describe('large diffs', () => {
  it('waits for the user before showing a diff too large to show at once', () => {
    const line = '+' + 'x'.repeat(99) + '\n'
    const big =
      'diff --git a/big.md b/big.md\n--- a/big.md\n+++ b/big.md\n@@ -0,0 +1,20000 @@\n' +
      line.repeat(Math.ceil(LARGE_DIFF / line.length) + 1)
    const { container } = render(<DiffView diff={big} path="big.md" />)
    expect(container.querySelectorAll('tr')).toHaveLength(0)
    fireEvent.click(screen.getByText('Show anyway'))
    expect(container.querySelectorAll('tr').length).toBeGreaterThan(0)
  })
})

it('settles after switching to another file', async () => {
  // A new empty "expanded" object on each render of a second diff
  // recomputed its lines, then its syntax colors, whose arrival rendered
  // again, forever: the app slowed down after the second click on a file.
  const code = (n: number) => `diff --git a/f${n}.ts b/f${n}.ts
--- a/f${n}.ts
+++ b/f${n}.ts
@@ -1,2 +1,2 @@
-export const a = ${n}
+export const a = ${n + 1}
 export const b = 2
`
  let renders = 0
  const counted = (diff: string) => (
    <Profiler id="diff" onRender={() => renders++}>
      <DiffView diff={diff} path="f.ts" loadFile={async () => null} />
    </Profiler>
  )
  const { rerender } = render(counted(code(1)))
  const shows = (text: string) =>
    waitFor(() => expect(document.body.textContent).toContain(text))
  await shows('a = 2')
  rerender(counted(code(5)))
  await shows('a = 6')
  await new Promise((r) => setTimeout(r, 300))
  renders = 0
  await new Promise((r) => setTimeout(r, 300))
  expect(renders).toBe(0)
})
