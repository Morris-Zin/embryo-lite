/** Whether the internet is good enough to fetch the whole list of goods without being asked. */
export function goodLine(): boolean {
  const line = (navigator as { connection?: { saveData?: boolean; effectiveType?: string } }).connection
  return !line || (!line.saveData && (line.effectiveType ?? '4g') === '4g')
}
