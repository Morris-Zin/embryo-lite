//! The server's own product search, so that the phone finds the same goods in the same order.
//!
//! The page writes text into `room` and calls a function with its length. Texts have a zero
//! byte after each one, which the database never holds.

// The server uses more of these files than the phone.
#[allow(dead_code)]
#[path = "../../../src/likely.rs"]
mod likely;
#[allow(dead_code)]
#[path = "../../../src/text.rs"]
mod text;

use std::cell::RefCell;

use likely::{Goods, Shelf};

#[derive(Default)]
struct Held {
    room: Vec<u8>,
    shelf: Shelf,
    /// Whether each product is still sold.
    active: Vec<bool>,
    short_names: Vec<(String, String)>,
    found: Vec<u32>,
}

thread_local! {
    static HELD: RefCell<Held> = RefCell::default();
}

fn with<T>(work: impl FnOnce(&mut Held) -> T) -> T {
    HELD.with_borrow_mut(work)
}

/// Where to write a text of so many bytes.
#[unsafe(no_mangle)]
pub extern "C" fn room(bytes: usize) -> *mut u8 {
    with(|held| {
        held.room = vec![0; bytes];
        held.room.as_mut_ptr()
    })
}

fn texts(room: &[u8]) -> Vec<&str> {
    let text = std::str::from_utf8(room).unwrap_or_default();
    text.split_terminator('\0').collect()
}

/// Takes all goods, in the order of their names. Each is five texts: `1` if it is still sold,
/// the code, the name, the brand, and its `search_text`.
#[unsafe(no_mangle)]
pub extern "C" fn take_goods() {
    with(|held| {
        let room = std::mem::take(&mut held.room);
        let texts = texts(&room);
        let (goods, _) = texts.as_chunks::<5>();
        held.active = goods.iter().map(|[active, ..]| *active == "1").collect();
        held.shelf = Shelf::new(goods.iter().map(|[_, code, name, brand, text]| Goods {
            code,
            name,
            brand,
            text,
        }));
    });
}

/// Takes all short names: each word, and then what it stands for.
#[unsafe(no_mangle)]
pub extern "C" fn take_short_names() {
    with(|held| {
        let room = std::mem::take(&mut held.room);
        let texts = texts(&room);
        let (pairs, _) = texts.as_chunks::<2>();
        let pairs = pairs
            .iter()
            .map(|[short, means]| (short.to_string(), means.to_string()));
        held.short_names = pairs.collect();
    });
}

/// Looks for the text and gives how many goods it found. `found` has their places.
#[unsafe(no_mangle)]
pub extern "C" fn find(with_inactive: bool, most: usize) -> usize {
    with(|held| {
        let room = std::mem::take(&mut held.room);
        let typed = std::str::from_utf8(&room).unwrap_or_default();
        let shown = |at: usize| with_inactive || held.active[at];
        let order = |one: usize, other: usize| one.cmp(&other);
        let found = (held.shelf).find(typed, &held.short_names, most, shown, order);
        held.found = found.into_iter().map(|(at, _)| at as u32).collect();
        held.found.len()
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn found() -> *const u32 {
    with(|held| held.found.as_ptr())
}
