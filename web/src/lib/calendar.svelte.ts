/** The shops' date on the screen, which moves on when a page stays open overnight. */
import { dayAgo } from './show.ts'

class Calendar {
  today = $state(dayAgo(0))

  constructor() {
    const look = () => (this.today = dayAgo(0))
    setInterval(look, 30_000)
    if (typeof document !== 'undefined') document.addEventListener('visibilitychange', look)
  }
}

export const calendar = new Calendar()
