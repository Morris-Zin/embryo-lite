import { Failure } from './api.ts'

export type Expense = {
  id: number; number: string; category: string; note: string | null; amount_cents: number
  method: string; entered_by: string; voided: boolean
}
type Answer = { status: number; body: unknown } | null
type Reader = {
  get<T>(path: string): Promise<T>
  post<T>(path: string, body: unknown): Promise<T>
}

export function expensesPath(shop: number, date: string): string {
  return `/expenses?shop_id=${shop}&from=${date}&to=${date}`
}

/** Read the total independently of the first hundred entries. A waiting amount is never part of it. */
export async function expenses(reader: Reader, shop: number, date: string) {
  const paths = [
    expensesPath(shop, date),
    `/reports/profit?shop_id=${shop}&from=${date}&to=${date}`,
    `/cash-day?shop_id=${shop}&date=${date}`,
  ]
  let answers: Answer[] = []
  try {
    answers = (await reader.post<{ answers: Answer[] }>('/together', { paths })).answers
  } catch (error) {
    if (!(error instanceof Failure && [404, 405].includes(error.status))) throw error
  }
  async function read<T>(i: number): Promise<T> {
    const answer = answers[i]
    if (!answer) return reader.get<T>(paths[i]!)
    if (answer.status !== 200) {
      const body = answer.body as { error?: string } | null
      throw new Failure(body?.error ?? 'internal', answer.status)
    }
    return answer.body as T
  }
  type Profit = { shops: { shop_id: number; expenses_cents: number }[] }
  type Cash = { waiting_expenses?: number; waiting_expenses_cents?: number }
  // A missing or unavailable cash day need not hide the posted entries.
  const cashDay = read<Cash>(2).catch((error): Cash => {
    if (error instanceof Failure && (error.status === 401 || error.status === 403)) throw error
    return {}
  })
  const [rows, profit, cash] = await Promise.all([read<Expense[]>(0), read<Profit>(1), cashDay])
  const total = profit.shops.find((s) => s.shop_id === shop)?.expenses_cents
  const waiting = typeof cash.waiting_expenses === 'number' && typeof cash.waiting_expenses_cents === 'number'
    ? { count: cash.waiting_expenses, cents: cash.waiting_expenses_cents } : null
  return { rows, total, waiting }
}
