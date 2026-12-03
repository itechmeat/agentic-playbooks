// @vitest-environment happy-dom
// The repair object the run page shows for a failed run (`RunRepair`,
// placed under the failure reason): the failed node, its status and output
// tail, the steps that fed it, and why the playbook cannot be patched.
import { describe, it, expect, afterEach } from 'vitest'
import { flushSync, mount, unmount } from 'svelte'

import RunRepair from '../lib/RunRepair.svelte'
import type { RepairView } from '../lib/api.gen'

const repair = (over: Partial<RepairView> = {}): RepairView => ({
  node: 'check',
  status: 'failed',
  output: 'gate refused: <b>empty</b>',
  output_clipped: false,
  fed_by: ['fetch'],
  playbook_id: 'gate',
  playbook_version: '1.2.0',
  scope: 'project',
  params: {},
  patchable: true,
  ...over,
})

let app: ReturnType<typeof mount> | null = null
afterEach(() => {
  if (app) unmount(app)
  app = null
  document.body.innerHTML = ''
})

const show = (r: RepairView | null) => {
  app = mount(RunRepair, { target: document.body, props: { repair: r } })
  flushSync()
}
const byTestId = (id: string) => document.querySelector<HTMLElement>(`[data-testid="${id}"]`)

describe('RunView repair', () => {
  it('a failed run shows what failed', () => {
    show(repair())
    expect(byTestId('run-repair-node')!.textContent).toContain('check')
    expect(byTestId('run-repair-node')!.textContent).toContain('failed')
    expect(byTestId('run-repair-node')!.textContent).toContain('fetch')
    // The output renders as plain text.
    expect(byTestId('run-repair-output')!.textContent).toBe('gate refused: <b>empty</b>')
    expect(byTestId('run-repair-output')!.querySelector('b')).toBeNull()
    expect(byTestId('run-repair-playbook')!.textContent).toContain('1.2.0')
    expect(byTestId('run-repair-why-not')).toBeNull()
  })

  it('says why a shipped playbook is not patched, and names no node for a goal failure', () => {
    show(repair({ node: null, status: null, output: '', scope: 'global', patchable: false, why_not: 'the playbook ships with apb: a defect in it is an apb defect, report it' }))
    expect(byTestId('run-repair-node')!.textContent).toContain('No failed node')
    expect(byTestId('run-repair-output')).toBeNull()
    expect(byTestId('run-repair-why-not')!.textContent).toContain('ships with apb')
  })

  it('shows nothing for a run without a repair object', () => {
    show(null)
    expect(byTestId('run-repair')).toBeNull()
  })
})
