/** The two units configured on the selected product. Values stay in sale units on the order. */
export type ProductUnits = { sale_unit: string; purchase_unit: string; units_per_purchase_unit: number }
export type QuantityUnit = { id: 'sale' | 'purchase'; label: string; factor: number }

export function quantityUnits(product: ProductUnits): QuantityUnit[] {
  const sold = product.sale_unit.trim()
  if (!sold) return []
  const units: QuantityUnit[] = [{ id: 'sale', label: sold, factor: 1 }]
  const bought = product.purchase_unit.trim()
  const size = product.units_per_purchase_unit
  if (bought && bought.normalize('NFC').toLowerCase() !== sold.normalize('NFC').toLowerCase()
      && Number.isSafeInteger(size) && size > 1 && size <= 1_000_000) {
    units.push({ id: 'purchase', label: bought, factor: size })
  }
  return units
}

/** A choice must be explicit. Reject quantities the order cannot save rather than silently rounding. */
export function inSaleUnits(amount: string, selected: string, units: readonly QuantityUnit[]): number | null {
  const text = amount.trim().replace(/[၀-၉]/g, (digit) => String(digit.charCodeAt(0) - 0x1040))
  const unit = units.find(({ id }) => id === selected)
  if (!unit || !/^\d+$/.test(text)) return null
  const total = Number(text) * unit.factor
  return Number.isSafeInteger(total) && total > 0 && total <= 1_000_000 ? total : null
}
