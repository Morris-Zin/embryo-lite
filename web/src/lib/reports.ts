export type ShopProfit = {
  shop_id: number
  shop: string
  net_sales_cents: number
  cost_of_goods_cents: number
  gross_profit_cents: number
  expenses_cents: number
  stock_count_changes_cents: number
  cost_corrections_cents: number
  supplier_returns_cents: number
  net_profit_cents: number
  net_received_cents: number
  paid_to_suppliers_cents: number
  received_from_suppliers_cents: number
}
export type Profit = { from: string; to: string; shops: ShopProfit[] }

export type ShopToday = {
  date: string
  vouchers: number
  sales_cents: number
  returns_cents: number
  net_sales_cents: number
  received_cents: number
  refunded_cents: number
  net_received_cents: number
  due_from_today_cents: number
  expenses_cents: number
  paid_to_suppliers_cents?: number
  received_from_suppliers_cents?: number
}

export type Line = { id: number; name: string; unit: string; qty: number; foc: boolean; amount_cents: number; gross_profit_cents: number }
export type Voucher = {
  id: number
  number: string
  date: string
  created_at: number
  shop: string
  customer: string | null
  entered_by: string
  remark: string | null
  discount_cents: number
  total_cents: number
  returned_cents: number
  /** What the customer's returns took off this voucher. */
  credited_cents: number
  due_cents: number
  cost_cents: number
  gross_profit_cents: number
  lines: Line[]
}
export type Vouchers = {
  /** Later than asked for when the person may not look back that far. */
  from: string
  totals: { vouchers: number; total_cents: number; due_cents: number; returns_cents: number; gross_profit_after_returns_cents: number }
  vouchers: Voucher[]
}

export type Debt = { customer_id: number; customer: string; phone: string | null; shop_id: number; shop: string; vouchers: number; oldest: string; due_cents: number }

type Amount = Exclude<keyof ShopProfit, 'shop' | 'shop_id'>

/** In the order they are added and taken off. The same words as in the desktop app. */
export const PROFIT_LINES: [Amount, string][] = [
  ['net_sales_cents', 'အသားတင် ရောင်းချတန်ဖိုး'],
  ['cost_of_goods_cents', 'ရောင်းကုန် ကုန်ကျစရိတ်'],
  ['gross_profit_cents', 'အကြမ်းအမြတ်'],
  ['expenses_cents', 'အသုံးစရိတ်'],
  ['stock_count_changes_cents', 'လက်ကျန်စစ်ဆေးမှု ကွာခြားချက်'],
  ['cost_corrections_cents', 'ကုန်ကျစရိတ် ပြင်ဆင်ချက်'],
  ['supplier_returns_cents', 'ကုန်ဝယ်ပြန်ပို့ ကွာခြားချက်'],
  ['net_profit_cents', 'အသားတင်အမြတ်'],
  ['net_received_cents', 'အသားတင် ရရှိငွေ'],
  ['paid_to_suppliers_cents', 'ရောင်းသူများအား ပေးငွေ'],
  ['received_from_suppliers_cents', 'ရောင်းသူများထံမှ ပြန်ရငွေ'],
]

const RARE: Amount[] = ['stock_count_changes_cents', 'cost_corrections_cents', 'supplier_returns_cents', 'received_from_suppliers_cents']

/** Lines that are nothing on most days show only when there is something. */
export function profitLines(shop: ShopProfit): [string, number][] {
  return PROFIT_LINES.filter(([field]) => shop[field] !== 0 || !RARE.includes(field)).map(([field, name]) => [name, shop[field]])
}

export function allShops(shops: ShopProfit[]): ShopProfit {
  const total = { shop_id: 0, shop: '' } as ShopProfit
  for (const [field] of PROFIT_LINES) total[field] = shops.reduce((sum, shop) => sum + shop[field], 0)
  return total
}
