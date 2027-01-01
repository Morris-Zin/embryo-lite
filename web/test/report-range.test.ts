import { describe, expect, it } from 'vitest'
import { reportRange } from '../src/lib/show.ts'

describe('report date selection', () => {
  const today = '2028-02-29'

  it('publishes a copy, independent of edits to the picker', () => {
    const draft = { from: '2028-02-28', to: today }
    const selected = reportRange(draft, today)
    draft.from = '2028-03-01'
    expect(selected).toEqual({ from: '2028-02-28', to: today })
    expect(reportRange(draft, today)).toBeNull()
    expect(reportRange({ from: today, to: today }, today)).toEqual({ from: today, to: today })
  })

  it('does not publish empty, reversed or future date input', () => {
    for (const [from, to] of [
      ['', today],
      [today, ''],
      [today, '2028-02-28'],
      [today, '2028-03-01'],
      ['2028-03-01', '2028-03-02'],
      ['10000-01-01', '10000-01-01'],
    ] as const) expect(reportRange({ from, to }, today)).toBeNull()
  })
})
