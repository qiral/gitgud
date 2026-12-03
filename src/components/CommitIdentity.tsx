// Who a commit is made as, shown under the commit box and editable for this
// repository or for all of them, plus the co-authors a commit credits.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { Plus, TriangleAlert, UserRound, UsersRound, X } from 'lucide-react'
import { errorMessage, git, type Identity, type Person } from '../lib/git'
import { useTranslation } from '../i18n'
import Dialog from './Dialog'

/**
 * The identity of `repo`: undefined while it loads or when it can't be read,
 * so nothing warns about an identity nobody looked at. Read again whenever
 * the panel comes back into view, as it can be changed outside the app.
 */
export function useIdentity(repo: string, hidden: boolean) {
  const [identity, setIdentity] = useState<Identity | undefined>()
  const reload = useCallback(() => {
    let cancelled = false
    git
      .identity(repo)
      .then((id) => !cancelled && setIdentity(id ?? undefined))
      .catch(() => !cancelled && setIdentity(undefined))
    return () => {
      cancelled = true
    }
  }, [repo])
  useEffect(() => {
    if (!hidden) return reload()
  }, [hidden, reload])
  return { identity, reload }
}

/** True when git would refuse to commit for lack of a name or email. */
export const isMissing = (identity: Identity | undefined) =>
  !!identity && (!identity.name || !identity.email)

/** The line under the commit box naming who commits; opens the editor. */
export function IdentityLine({
  identity,
  onEdit,
}: {
  identity: Identity | undefined
  onEdit: () => void
}) {
  const { t } = useTranslation()
  if (!identity) return null
  if (isMissing(identity))
    return (
      <button
        onClick={onEdit}
        className="mt-1 flex w-full min-w-0 items-center gap-1.5 rounded px-1 py-0.5 text-left text-xs text-removed hover:bg-hover"
      >
        <TriangleAlert className="size-3.5 shrink-0" />
        <span className="truncate">{t('identity.missing')}</span>
      </button>
    )
  const local =
    identity.name?.scope === 'local' || identity.email?.scope === 'local'
  return (
    <button
      onClick={onEdit}
      title={t('identity.edit')}
      className="mt-1 flex w-full min-w-0 items-center gap-1.5 rounded px-1 py-0.5 text-left text-xs text-muted hover:bg-hover hover:text-fg"
    >
      <UserRound className="size-3.5 shrink-0" />
      <span className="truncate">
        {identity.name?.value} &lt;{identity.email?.value}&gt;
      </span>
      <span className="ml-auto shrink-0 rounded border border-line px-1 text-[10px] tracking-wide uppercase">
        {local ? t('identity.scope-repo') : t('identity.scope-global')}
      </span>
    </button>
  )
}

/** Edits the name and email, for this repository or globally. */
export function IdentityDialog({
  repo,
  identity,
  onClose,
  onSaved,
}: {
  repo: string
  identity: Identity | undefined
  onClose: () => void
  onSaved: () => void
}) {
  const { t } = useTranslation()
  const local =
    identity?.name?.scope === 'local' || identity?.email?.scope === 'local'
  const [name, setName] = useState(identity?.name?.value ?? '')
  const [email, setEmail] = useState(identity?.email?.value ?? '')
  // A repo that already has its own keeps it; otherwise both are offered,
  // with the global one picked when there's nothing yet to override.
  const [global, setGlobal] = useState(!local && !identity?.email)
  const [error, setError] = useState<string | null>(null)
  const [saving, setSaving] = useState(false)

  async function run(action: () => Promise<void>) {
    setSaving(true)
    setError(null)
    try {
      await action()
      onSaved()
      onClose()
    } catch (e) {
      setError(errorMessage(e))
    } finally {
      setSaving(false)
    }
  }

  const valid = name.trim() !== '' && /^[^\s<>]+@[^\s<>]+$/.test(email.trim())
  const field =
    'w-full rounded border border-line bg-bg px-2 py-1 outline-none select-text focus:border-accent'

  return (
    <Dialog title={t('identity.title')} onClose={onClose}>
      <form
        className="flex flex-col gap-3"
        onSubmit={(e) => {
          e.preventDefault()
          if (valid && !saving)
            run(() => git.setIdentity(repo, global, name, email))
        }}
      >
        <p className="text-xs text-muted">{t('identity.explain')}</p>
        <label className="flex flex-col gap-1">
          <span className="text-xs text-muted">{t('identity.name')}</span>
          <input
            autoFocus
            value={name}
            onChange={(e) => setName(e.target.value)}
            className={field}
          />
        </label>
        <label className="flex flex-col gap-1">
          <span className="text-xs text-muted">{t('identity.email')}</span>
          <input
            type="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            className={field}
          />
        </label>
        <fieldset className="flex flex-col gap-1">
          <label className="flex items-center gap-2">
            <input
              type="radio"
              checked={!global}
              onChange={() => setGlobal(false)}
            />
            {t('identity.for-repo')}
          </label>
          <label className="flex items-center gap-2">
            <input
              type="radio"
              checked={global}
              onChange={() => setGlobal(true)}
            />
            {t('identity.for-all')}
          </label>
        </fieldset>
        {error && <p className="text-xs text-removed">{error}</p>}
        <div className="flex items-center gap-2">
          {local && (
            <button
              type="button"
              disabled={saving}
              onClick={() => run(() => git.resetIdentity(repo))}
              className="rounded px-2 py-1 text-xs text-muted hover:bg-hover hover:text-fg disabled:opacity-40"
            >
              {t('identity.use-global')}
            </button>
          )}
          <div className="flex-1" />
          <button
            type="button"
            onClick={onClose}
            className="rounded border border-line px-3 py-1 hover:bg-hover"
          >
            {t('identity.cancel')}
          </button>
          <button
            type="submit"
            disabled={!valid || saving}
            className="rounded bg-accent px-3 py-1 font-medium text-on-accent hover:opacity-90 disabled:opacity-40"
          >
            {t('identity.save')}
          </button>
        </div>
      </form>
    </Dialog>
  )
}

const samePerson = (a: Person, b: Person) =>
  a.email.toLowerCase() === b.email.toLowerCase()

/** "Name <email>" typed by hand, or null. */
export function parsePerson(text: string): Person | null {
  const m = /^\s*([^<>\n]+?)\s*<([^\s<>]+@[^\s<>]+)>\s*$/.exec(text)
  return m ? { name: m[1], email: m[2] } : null
}

/** The people a commit credits as co-authors, and a picker to add more. */
export function CoAuthors({
  repo,
  value,
  onChange,
  self,
  disabled,
}: {
  repo: string
  value: Person[]
  onChange: (people: Person[]) => void
  /** The committer's email, left out of the suggestions. */
  self?: string
  disabled?: boolean
}) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  const [query, setQuery] = useState('')
  const [authors, setAuthors] = useState<Person[] | null>(null)
  const box = useRef<HTMLDivElement>(null)

  // Asked once the picker opens, not for every repo that's merely shown.
  useEffect(() => {
    if (!open || authors) return
    git
      .recentAuthors(repo)
      .then((list) => setAuthors(list ?? []))
      .catch(() => setAuthors([]))
  }, [open, authors, repo])
  useEffect(() => setAuthors(null), [repo])

  // Clicking anywhere else closes it.
  useEffect(() => {
    if (!open) return
    const close = (e: MouseEvent) =>
      box.current && !box.current.contains(e.target as Node) && setOpen(false)
    window.addEventListener('mousedown', close)
    return () => window.removeEventListener('mousedown', close)
  }, [open])

  const typed = parsePerson(query)
  const matches = useMemo(() => {
    const q = query.trim().toLowerCase()
    return (authors ?? [])
      .filter((p) => p.email.toLowerCase() !== self?.toLowerCase())
      .filter((p) => !value.some((v) => samePerson(v, p)))
      .filter(
        (p) =>
          !q ||
          p.name.toLowerCase().includes(q) ||
          p.email.toLowerCase().includes(q),
      )
      .slice(0, 8)
  }, [authors, query, value, self])

  function add(person: Person) {
    if (!value.some((v) => samePerson(v, person))) onChange([...value, person])
    setQuery('')
    setOpen(false)
  }

  return (
    <div ref={box} className="relative mt-1 flex flex-wrap items-center gap-1">
      {value.map((p) => (
        <span
          key={p.email}
          title={`${p.name} <${p.email}>`}
          className="flex max-w-full min-w-0 items-center gap-1 rounded-full border border-line bg-bg py-0.5 pr-1 pl-2 text-xs"
        >
          <span className="truncate">{p.name}</span>
          <button
            onClick={() => onChange(value.filter((v) => v !== p))}
            disabled={disabled}
            aria-label={t('identity.remove-co-author', { name: p.name })}
            className="rounded-full text-muted hover:text-fg"
          >
            <X className="size-3" />
          </button>
        </span>
      ))}
      <button
        onClick={() => setOpen((o) => !o)}
        disabled={disabled}
        className="flex items-center gap-1 rounded px-1 py-0.5 text-xs text-muted hover:bg-hover hover:text-fg disabled:opacity-40"
      >
        {value.length ? (
          <Plus className="size-3.5" />
        ) : (
          <UsersRound className="size-3.5" />
        )}
        {t('identity.add-co-author')}
      </button>
      {open && (
        <div className="absolute bottom-full left-0 z-30 mb-1 w-72 max-w-full rounded border border-line bg-panel p-1 shadow-lg">
          <input
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') setOpen(false)
              if (e.key !== 'Enter') return
              e.preventDefault()
              const pick = typed ?? matches[0]
              if (pick) add(pick)
            }}
            placeholder={t('identity.co-author-placeholder')}
            className="mb-1 w-full rounded border border-line bg-bg px-2 py-1 text-xs outline-none select-text focus:border-accent"
          />
          {typed && <PersonRow person={typed} onPick={add} />}
          {matches.map((p) => (
            <PersonRow key={p.email} person={p} onPick={add} />
          ))}
          {authors && !typed && matches.length === 0 && (
            <p className="px-2 py-1 text-xs text-muted">
              {t('identity.co-author-hint')}
            </p>
          )}
        </div>
      )}
    </div>
  )
}

function PersonRow({
  person,
  onPick,
}: {
  person: Person
  onPick: (p: Person) => void
}) {
  return (
    <button
      onClick={() => onPick(person)}
      className="flex w-full min-w-0 flex-col rounded px-2 py-1 text-left text-xs hover:bg-hover"
    >
      <span className="truncate">{person.name}</span>
      <span className="truncate text-muted">{person.email}</span>
    </button>
  )
}
