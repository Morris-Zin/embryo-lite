import { describe, expect, it } from 'vitest'
import { inSaleUnits, quantityUnits } from '../src/lib/order-quantity.ts'
import { choose, confirmUnit, pieces, prepare, type Choice } from '../src/lib/order.ts'

const pen: Choice = { id: 1, name: 'Test pen', code: 'T1', sale_unit: 'piece', purchase_unit: 'box', units_per_purchase_unit: 12, active: true, exact: true }
const read = { text: 'T1', qty: 2, unit: 'carton', crossed_out: false, available: null }

describe('explicit order units', () => {
  it('shows only distinct configured units with a usable whole pack size', () => {
    expect(quantityUnits(pen)).toEqual([{ id: 'sale', label: 'piece', factor: 1 }, { id: 'purchase', label: 'box', factor: 12 }])
    for (const size of [0, 1, 1.5, NaN, Infinity, 1_000_001]) {
      expect(quantityUnits({ ...pen, units_per_purchase_unit: size })).toHaveLength(1)
    }
    expect(quantityUnits({ ...pen, purchase_unit: ' PIECE ' })).toHaveLength(1)
    expect(quantityUnits({ ...pen, purchase_unit: ' ' })).toHaveLength(1)
    expect(quantityUnits({ ...pen, sale_unit: ' ' })).toEqual([])
  })

  it('does not multiply a sale unit just because its configured purchase name is an alias', () => {
    for (const [sold, bought] of [
      ['box', 'boxes'], ['BOXES', 'box'], ['box', 'ဘူး'], ['ဗူး', 'bx'],
      ['ctn', 'cartons'], ['အဖာ', 'carton'], ['bag', 'အိတ်'],
    ] as const) {
      const product = { ...pen, sale_unit: sold, purchase_unit: bought }
      const units = quantityUnits(product)
      expect(units).toEqual([{ id: 'sale', label: sold, factor: 1 }])
      expect(inSaleUnits('2', 'purchase', units)).toBeNull()
      expect(inSaleUnits('2', 'sale', units)).toBe(pieces({ ...read, unit: bought }, product).qty)
    }
    // Distinct physical containers still offer the configured factor when explicitly chosen.
    const distinct = { ...pen, sale_unit: 'box', purchase_unit: 'carton' }
    expect(inSaleUnits('2', 'purchase', quantityUnits(distinct))).toBe(24)
  })

  it('requires both a whole count and an explicit unit, including after clearing a field', () => {
    const units = quantityUnits(pen)
    expect(inSaleUnits('၂', '', units)).toBeNull()
    expect(inSaleUnits('၂', 'sale', units)).toBe(2)
    expect(inSaleUnits('၂', 'purchase', units)).toBe(24)
    expect(inSaleUnits('2', 'carton', units)).toBeNull()
    for (const s of ['', ' ', '0', '-1', '1e2', '2.5', '1,0', '1000001', 'Infinity']) {
      expect(inSaleUnits(s, 'sale', units)).toBeNull()
    }
    expect(inSaleUnits('1000000', 'sale', units)).toBe(1_000_000)
    expect(inSaleUnits('83333', 'purchase', units)).toBe(999_996)
    expect(inSaleUnits('83334', 'purchase', units)).toBeNull()
  })

  it('never applies a stale product selection or carries a converted count onto another item', () => {
    const unresolved = choose(prepare(1, read, []), pen)
    expect(unresolved.qty).toBeNull()
    const next = confirmUnit(unresolved, pen.id, 24)
    expect(next.qty).toBe(24)
    expect(confirmUnit(next, pen.id, 48)).toBe(next)
    expect(confirmUnit(unresolved, 999, 24)).toBe(unresolved)
    expect(confirmUnit(unresolved, pen.id, 1_000_001)).toBe(unresolved)
    expect(choose(next, pen).qty).toBe(24)
    const carton = { ...pen, id: 2, name: 'Other item', sale_unit: 'carton' }
    expect(choose(next, carton).qty).toBeNull()
    expect(choose({ ...next, unitChosen: false }, carton).qty).toBe(24)
  })
})
