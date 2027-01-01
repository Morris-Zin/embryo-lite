/** Works for very large amounts too, and needs no language data from the browser. */
function grouped(value: number): string {
  return String(value).replace(/\B(?=(\d{3})+(?!\d))/g, ',')
}

/** `123456700` becomes `1,234,567`. Cents show only when there are any. */
export function money(cents: number): string {
  const size = Math.abs(cents)
  const part = size % 100
  const text = grouped((size - part) / 100) + (part ? `.${String(part).padStart(2, '0')}` : '')
  return cents < 0 ? `-${text}` : text
}

/** Costs are shared out to the cent. On a phone only whole kyat matter. */
export function kyat(cents: number): string {
  return money(Math.round(cents / 100) * 100)
}

export function count(qty: number): string {
  return (qty < 0 ? '-' : '') + grouped(Math.abs(qty))
}

/** Myanmar is always 6 hours 30 minutes ahead. */
const AHEAD = (6 * 60 + 30) * 60

/** `2026-12-24` as `24/12/2026`. */
export function day(date: string): string {
  return date.split('-').reverse().join('/')
}

/** Seconds since 1970 as `17:05`. */
export function clock(seconds: number): string {
  return new Date((seconds + AHEAD) * 1000).toISOString().slice(11, 16)
}

export function now(): number {
  return Math.floor(Date.now() / 1000)
}

/** The shops' date, some days ago. */
export function dayAgo(days: number, at = now()): string {
  return new Date((at + AHEAD - days * 86_400) * 1000).toISOString().slice(0, 10)
}

export type Days = { from: string; to: string }

/** Native date inputs emit an ISO date or an empty string. Publish only completed, past-or-present ranges. */
export function reportRange(draft: Days, today: string): Days | null {
  const { from, to } = draft
  // Fixed-width dates compare chronologically; extended years must not slip past the maximum.
  if (!/^\d{4}-\d{2}-\d{2}$/.test(from) || !/^\d{4}-\d{2}-\d{2}$/.test(to)) return null
  return from <= to && to <= today ? { from, to } : null
}

export const PERIODS = ['ယနေ့', 'မနေ့က', '၇ ရက်အတွင်း', 'ဤလ', 'ယခင်လ'] as const

export function period(index: number, at = now()): Days {
  const today = dayAgo(0, at)
  const firstOfMonth = `${today.slice(0, 7)}-01`
  switch (index) {
    case 1:
      return { from: dayAgo(1, at), to: dayAgo(1, at) }
    case 2:
      return { from: dayAgo(6, at), to: today }
    case 3:
      return { from: firstOfMonth, to: today }
    case 4: {
      const last = dayAgo(Number(today.slice(8)), at)
      return { from: `${last.slice(0, 7)}-01`, to: last }
    }
    default:
      return { from: today, to: today }
  }
}
