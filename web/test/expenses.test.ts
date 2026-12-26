import { expect, test } from 'vitest'
import { Failure } from '../src/lib/api.ts'
import { expenses, expensesPath } from '../src/lib/expenses.ts'

const date = '2024-02-29'
const profit = { shops: [{ shop_id: 2, expenses_cents: 12345 }] }
const never = async (): Promise<never> => { throw new Error('unexpected request') }

test('one trip keeps the posted total separate from pending entries', async () => {
  const cash = { waiting_expenses: 2, waiting_expenses_cents: 340 }
  const post = async <T>(path: string, body: unknown) => {
    expect(path).toBe('/together')
    expect(body).toEqual({ paths: [
      '/expenses?shop_id=2&from=2024-02-29&to=2024-02-29',
      '/reports/profit?shop_id=2&from=2024-02-29&to=2024-02-29',
      '/cash-day?shop_id=2&date=2024-02-29',
    ] })
    return { answers: [[], profit, cash].map(body => ({ status: 200, body })) } as T
  }
  expect(await expenses({ post, get: never }, 2, date)).toEqual({ rows: [], total: 12345, waiting: { count: 2, cents: 340 } })
})

test('before the waiting figures existed the count is unknown', async () => {
  const post = async (): Promise<never> => { throw new Failure('not_found', 404) }
  const get = async <T>(path: string) => (path === expensesPath(2, date) ? [] : path.startsWith('/reports/') ? profit : {}) as T
  expect(await expenses({ post, get }, 2, date)).toEqual({ rows: [], total: 12345, waiting: null })
})

test('an unanswered item is asked alone and a refused answer is not presented as zero', async () => {
  const get = async <T>(path: string) => {
    expect(path).toBe(expensesPath(2, date))
    return [] as T
  }
  const post = async <T>() => ({ answers: [null, { status: 200, body: profit }, { status: 403, body: { error: 'forbidden' } }] }) as T
  await expect(expenses({ post, get }, 2, date)).rejects.toMatchObject({ status: 403 })
})

test('a missing cash day leaves the posted total and entries available', async () => {
  const post = async <T>() => ({ answers: [
    { status: 200, body: [{ id: 9 }] }, { status: 200, body: profit }, { status: 404, body: { error: 'not_found' } },
  ] }) as T
  expect(await expenses({ post, get: never }, 2, date)).toEqual({ rows: [{ id: 9 }], total: 12345, waiting: null })
})
