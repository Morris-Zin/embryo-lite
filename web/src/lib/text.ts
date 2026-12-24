/** The same spelling the server uses for searching. See src/text.rs. */
export function clean(value: string): string {
  return value
    .normalize('NFC')
    .replace(/[\u200B-\u200D\u2060\uFEFF]/g, '')
    .trim()
    .replaceAll('\u1036\u102F', '\u102F\u1036')
    .replaceAll('\u1036\u1030', '\u1030\u1036')
}

export function code(value: string): string {
  return clean(value).replace(/[\u1040-\u1049]/g, (digit) => String(digit.charCodeAt(0) - 0x1040))
}

/** The pieces of a search. A match must contain every one of them. */
export function words(value: string): string[] {
  return code(value).toLowerCase().split(/\s+/).filter(Boolean).slice(0, 8)
}
