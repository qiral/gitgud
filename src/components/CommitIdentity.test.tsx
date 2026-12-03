import { expect, it } from 'vitest'
import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { mockIPC } from '@tauri-apps/api/mocks'
import ChangesPanel from './ChangesPanel'
import { parsePerson } from './CommitIdentity'
import type { FileChange } from '../lib/git'

const repo = { path: '/r', name: 'r' }
const act = async (_: string, action: () => Promise<unknown>) => {
  await action()
  return true
}
const staged: FileChange = {
  path: 'a.txt',
  index: 'M',
  worktree: '.',
  untracked: false,
  conflicted: false,
} as FileChange

function panel() {
  return render(
    <ChangesPanel
      repo={repo}
      files={[staged]}
      merging={null}
      rebasing={null}
      hasCommits
      selection={null}
      onSelect={() => {}}
      busy={false}
      onStash={() => {}}
      act={act}
    />,
  )
}

it('asks for a name and email instead of failing to commit', async () => {
  const calls: [string, unknown][] = []
  let identity = { name: null, email: null } as unknown
  mockIPC((cmd, args) => {
    calls.push([cmd, args])
    if (cmd === 'commit_identity') return identity
    if (cmd === 'set_identity') {
      identity = {
        name: { value: 'Ada', scope: 'local' },
        email: { value: 'ada@x.io', scope: 'local' },
      }
    }
  })
  panel()
  await screen.findByText(/No name or email for commits yet/)
  fireEvent.change(screen.getByPlaceholderText('Commit message'), {
    target: { value: 'first' },
  })
  fireEvent.click(screen.getByRole('button', { name: /Commit/ }))

  const dialog = await screen.findByRole('dialog', { name: 'Commit identity' })
  expect(calls.some(([cmd]) => cmd === 'commit')).toBe(false)
  fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Ada' } })
  fireEvent.change(screen.getByLabelText('Email'), {
    target: { value: 'ada@x.io' },
  })
  fireEvent.click(screen.getByLabelText('This repository only'))
  fireEvent.click(screen.getByRole('button', { name: 'Save' }))
  await waitFor(() => expect(dialog.isConnected).toBe(false))
  expect(calls).toContainEqual([
    'set_identity',
    { repo: '/r', global: false, name: 'Ada', email: 'ada@x.io' },
  ])
  await screen.findByText('Ada <ada@x.io>')
})

it('credits picked co-authors on the commit', async () => {
  const calls: [string, unknown][] = []
  mockIPC((cmd, args) => {
    calls.push([cmd, args])
    if (cmd === 'commit_identity')
      return {
        name: { value: 'Me', scope: 'global' },
        email: { value: 'me@x.io', scope: 'global' },
      }
    if (cmd === 'recent_authors')
      return [
        { name: 'Me', email: 'me@x.io' },
        { name: 'Bob', email: 'bob@x.io' },
      ]
  })
  panel()
  await screen.findByText('Me <me@x.io>')
  fireEvent.click(screen.getByRole('button', { name: 'Co-author' }))
  await screen.findByText('bob@x.io')
  // The committer isn't offered as their own co-author.
  expect(screen.queryByText('me@x.io')).toBeNull()
  fireEvent.click(screen.getByText('Bob'))

  fireEvent.change(screen.getByPlaceholderText('Commit message'), {
    target: { value: 'pair work' },
  })
  fireEvent.click(screen.getByRole('button', { name: /Commit/ }))
  await waitFor(() =>
    expect(calls).toContainEqual([
      'commit',
      {
        repo: '/r',
        message: 'pair work',
        coAuthors: [{ name: 'Bob', email: 'bob@x.io' }],
      },
    ]),
  )
  // A commit's co-authors don't carry over to the next one.
  await waitFor(() => expect(screen.queryByLabelText('Remove Bob')).toBeNull())
})

it('reads a co-author typed as Name <email>', () => {
  expect(parsePerson(' Ada Lovelace <ada@x.io> ')).toEqual({
    name: 'Ada Lovelace',
    email: 'ada@x.io',
  })
  expect(parsePerson('Ada')).toBeNull()
  expect(parsePerson('<ada@x.io>')).toBeNull()
  expect(parsePerson('Ada <not an email>')).toBeNull()
})
