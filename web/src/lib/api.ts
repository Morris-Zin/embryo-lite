/** Everything the app asks the server goes through here. */

export class Failure extends Error {
  readonly code: string
  readonly detail: unknown
  readonly status: number

  constructor(code: string, status = 0, detail: unknown = null) {
    super(code)
    this.code = code
    this.status = status
    this.detail = detail
  }
}

/** Weak phone internet is slow but not dead, so this is generous. */
const PATIENCE = 25_000

export async function ask<T>(method: 'GET' | 'POST', path: string, token?: string | null, body?: unknown): Promise<T> {
  const stop = new AbortController()
  const timer = setTimeout(() => stop.abort(), PATIENCE)
  try {
    const headers: Record<string, string> = {}
    if (token) headers.authorization = `Bearer ${token}`
    if (body !== undefined) headers['content-type'] = 'application/json'
    const reply = await fetch(`/api${path}`, {
      method,
      headers,
      signal: stop.signal,
      body: body === undefined ? undefined : JSON.stringify(body),
    })
    const text = await reply.text()
    if (reply.ok) return (text ? JSON.parse(text) : null) as T
    let told: { error?: string; detail?: unknown } = {}
    try {
      told = JSON.parse(text)
    } catch {
      // A page from something between here and the server.
    }
    throw new Failure(told.error ?? 'no_answer', reply.status, told.detail)
  } catch (error) {
    if (error instanceof Failure) throw error
    throw new Failure('no_answer')
  } finally {
    clearTimeout(timer)
  }
}

export function problem(error: unknown): string {
  const code = error instanceof Failure ? error.code : 'internal'
  switch (code) {
    case 'no_answer':
      return 'ဆာဗာနှင့် ချိတ်ဆက်၍ မရပါ။ အင်တာနက်ကို စစ်ပါ'
    case 'wrong_login':
      return 'အသုံးပြုသူအမည် သို့မဟုတ် စကားဝှက် မှားနေသည်'
    case 'forbidden':
      return 'ဤလုပ်ဆောင်ချက်ကို ခွင့်ပြုမထားပါ'
    case 'try_again_later':
    case 'too_many_attempts':
      return 'အကြိမ်များလွန်းသည်။ တစ်မိနစ်ခန့် စောင့်ပြီး ထပ်လုပ်ပါ'
    case 'invalid_date':
      return 'ဤနေ့ကို မရွေးနိုင်ပါ'
    case 'busy':
    case 'internal':
      return 'ဆာဗာ အလုပ်များနေသည်။ ခဏနေ ထပ်လုပ်ပါ'
    default:
      return `ဆာဗာက လက်မခံပါ (${code})`
  }
}
