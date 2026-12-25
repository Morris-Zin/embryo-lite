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

/**
 * `key` lets the server save something once, however often it is sent. With `token` it only goes
 * if that one is still signed in, in the same shop.
 */
export type More = { key?: string; patience?: number; token?: string | null }

export async function ask<T>(method: 'GET' | 'POST', path: string, token?: string | null, body?: unknown, more: More = {}): Promise<T> {
  const stop = new AbortController()
  const timer = setTimeout(() => stop.abort(), more.patience ?? PATIENCE)
  try {
    const headers: Record<string, string> = {}
    if (token) headers.authorization = `Bearer ${token}`
    const photo = body instanceof Blob
    if (body !== undefined) headers['content-type'] = photo ? 'image/jpeg' : 'application/json'
    if (more.key) headers['idempotency-key'] = more.key
    const reply = await fetch(`/api${path}`, {
      method,
      headers,
      signal: stop.signal,
      body: body === undefined ? undefined : photo ? body : JSON.stringify(body),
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
    case 'too_many_lookups':
      return 'ဖောက်သည်များ၏ ယခင်ဝယ်မှုကို ကြည့်သည့်အကြိမ် များလွန်းသည်။ တစ်နာရီအတွင်း ထပ်လုပ်ပါ'
    case 'no_reader':
      return 'ဓာတ်ပုံဖတ်ခြင်းကို မဖွင့်ရသေးပါ'
    case 'reader_busy':
    case 'not_read':
      return 'ဓာတ်ပုံကို မဖတ်နိုင်ပါ။ ထပ်လုပ်ပါ သို့မဟုတ် ပိုရှင်းသော ပုံ ရိုက်ပါ'
    case 'photo_not_sent':
    case 'unknown_photo':
      return 'ဓာတ်ပုံကို မပို့နိုင်သေးပါ။ အော်ဒါကို မသိမ်းရသေးပါ'
    case 'photo_too_large':
    case 'not_a_photo':
      return 'ဤဖိုင်ကို ဓာတ်ပုံအဖြစ် မဖွင့်နိုင်ပါ'
    case 'old_browser':
      return 'ဤဖုန်း၏ browser ဟောင်းနေ၍ ကုန်စာရင်းကို ကူး၍ မရပါ။ အင်တာနက်ဖြင့် ရှာနိုင်ပါသည်'
    case 'busy':
    case 'internal':
      return 'ဆာဗာ အလုပ်များနေသည်။ ခဏနေ ထပ်လုပ်ပါ'
    default:
      return `ဆာဗာက လက်မခံပါ (${code})`
  }
}
