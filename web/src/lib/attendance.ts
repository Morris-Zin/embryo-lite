import { dayAgo } from './show.ts'

/** A month in the shops' calendar. Do not count future days in the current month. */
export function attendancePath(shop: number | undefined, date: string, monthly: boolean, today: string): string {
  if (!shop || !/^\d{4}-\d{2}-\d{2}$/.test(date) || date > today) return ''
  if (!monthly) return `/attendance?date=${date}&shop_id=${shop}`
  const start = date.slice(0, 7)
  const next = new Date(`${start}-01T00:00:00Z`)
  if (Number.isNaN(next.getTime())) return ''
  next.setUTCMonth(next.getUTCMonth() + 1)
  const end = start === today.slice(0, 7) ? today : dayAgo(1, next.getTime() / 1000)
  return `/attendance/summary?from=${start}-01&to=${end}&shop_id=${shop}`
}

const status = {
  here: 'အလုပ်တွင်ရှိ', asked: 'ဆင်းခွင့်တောင်းထား', left: 'ဆင်းပြီး',
  absent: 'ပျက်ကွက်', none: 'မှတ်တမ်းမရှိ',
}
export type AttendanceStatus = keyof typeof status

export function attendanceStatus(state: AttendanceStatus, date: string, today: string): string {
  return state === 'here' && date < today ? 'အဆင်းမမှတ်' : status[state]
}
