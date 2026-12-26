import { expect, test } from 'vitest'
import { dayAgo } from '../src/lib/show.ts'
import { attendancePath, attendanceStatus } from '../src/lib/attendance.ts'

test('the selected shop and day stay together', () => {
  expect(attendancePath(7, '2024-02-29', false, '2024-03-05')).toBe('/attendance?date=2024-02-29&shop_id=7')
  expect(attendancePath(undefined, '2024-02-29', false, '2024-03-05')).toBe('')
  expect(attendancePath(7, '', false, '2024-03-05')).toBe('')
  expect(attendancePath(7, '2024-03-06', false, '2024-03-05')).toBe('')
})

test('the summary includes leap day and stops today in the current month', () => {
  expect(attendancePath(2, '2024-02-01', true, '2024-03-05')).toBe('/attendance/summary?from=2024-02-01&to=2024-02-29&shop_id=2')
  expect(attendancePath(2, '2024-03-01', true, '2024-03-05')).toBe('/attendance/summary?from=2024-03-01&to=2024-03-05&shop_id=2')
})

test('an open attendance record changes its label at shop midnight', () => {
  const midnight = Date.parse('2024-02-29T17:30:00Z') / 1000
  const before = dayAgo(0, midnight - 1)
  const after = dayAgo(0, midnight)
  expect(before).toBe('2024-02-29')
  expect(after).toBe('2024-03-01')
  expect(attendanceStatus('here', before, before)).toBe('အလုပ်တွင်ရှိ')
  expect(attendanceStatus('here', before, after)).toBe('အဆင်းမမှတ်')
  expect(attendanceStatus('here', after, after)).toBe('အလုပ်တွင်ရှိ')
  for (const state of ['left', 'asked', 'none', 'absent'] as const) {
    expect(attendanceStatus(state, before, after)).toBe(attendanceStatus(state, before, before))
  }
})
