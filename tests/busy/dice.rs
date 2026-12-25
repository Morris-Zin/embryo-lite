//! Numbers by chance, the same ones for the same seed.

use serde_json::{Value, json};

pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Self {
        // Mixed first, because the numbers of two seeds side by side would be the same ones.
        let mut first = Self(seed);
        Self(first.next().rotate_left(17) ^ seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    pub fn below(&mut self, end: u64) -> u64 {
        if end == 0 { 0 } else { self.next() % end }
    }

    pub fn pick(&mut self, length: usize) -> usize {
        usize::try_from(self.below(length as u64)).unwrap()
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Below `end`, and mostly small, as quantities are.
    pub fn small(&mut self, end: i64) -> i64 {
        let end = u64::try_from(end.max(1)).unwrap();
        let upto = self.below(end) + 1;
        i64::try_from(self.below(upto)).unwrap()
    }

    /// A few are chosen much more often than the others.
    pub fn popular(&mut self, length: usize) -> usize {
        let part = self.below(1_000) * self.below(1_000) * self.below(1_000);
        usize::try_from(part * length as u64 / 1_000_000_000).unwrap()
    }

    /// Changes one thing in a request to something that nobody should send.
    pub fn spoil(&mut self, body: &mut Value) {
        let mut at = body;
        loop {
            let deeper = self.chance(70);
            let inside = match at {
                Value::Object(fields) if !fields.is_empty() => fields.len(),
                Value::Array(items) if !items.is_empty() => items.len(),
                _ => break,
            };
            let chosen = self.pick(inside);
            match at {
                Value::Array(items) => {
                    if !deeper && self.chance(50) {
                        let twice = items[chosen].clone();
                        items.push(twice);
                        return;
                    }
                    at = &mut items[chosen];
                }
                Value::Object(fields) => {
                    let name = fields.keys().nth(chosen).unwrap().clone();
                    if !deeper && self.chance(20) {
                        fields.remove(&name);
                        return;
                    }
                    at = fields.get_mut(&name).unwrap();
                }
                _ => unreachable!(),
            }
        }
        let old = at.as_i64().unwrap_or(1);
        *at = match self.below(16) {
            0 => json!(old.wrapping_neg()),
            1 => json!(0),
            2 => json!(old.wrapping_add(1)),
            3 => json!(old.wrapping_sub(1)),
            4 => json!(i64::MAX),
            5 => json!(i64::MIN),
            6 => json!(1e300),
            7 => json!(0.5),
            8 => json!(""),
            9 => json!("\u{1F4A5}\u{0}'; --"),
            10 => json!("က".repeat(3_000)),
            11 => json!(old.to_string()),
            12 => json!([]),
            13 => json!({ "a": { "b": [] } }),
            14 => json!(true),
            _ => json!(4_000_000_000_000_000_i64),
        };
    }
}
