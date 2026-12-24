/** The page that is open, kept in the address so that the phone's back button works. */
class Place {
  #hash = $state(location.hash.slice(1))

  constructor() {
    addEventListener('hashchange', () => (this.#hash = location.hash.slice(1)))
  }
  get page(): string {
    return this.#hash.split('/')[0] ?? ''
  }
  get part(): string {
    return this.#hash.split('/')[1] ?? ''
  }
}

export const place = new Place()
