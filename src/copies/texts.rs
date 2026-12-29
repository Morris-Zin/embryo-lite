//! A catalogue repeats the same keys, units, brands and words many times.
//! Store neighbouring products in small compressed blocks. Reading a page
//! needs one block of working space, and a price edit replaces only its own
//! entry. The restart file and the API both still use ordinary JSON.

use std::sync::Arc;

use lz4_flex::block::{compress, decompress_into};
use serde::de::{SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

use super::Product;

struct Block {
    length: usize,
    data: Vec<u8>,
}

#[derive(Clone)]
pub(super) struct Text {
    block: Arc<Block>,
    start: usize,
    end: usize,
}

#[derive(Default)]
pub(super) struct Reader {
    block: Option<Arc<Block>>,
    data: Vec<u8>,
}

impl Reader {
    pub(super) fn get(&mut self, text: &Text) -> &[u8] {
        let block = &text.block;
        if !self
            .block
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, block))
        {
            self.data.resize(block.length, 0);
            // Both the bytes and lengths are private, produced by flush below.
            // Nothing from a file or from the caller is taken as compressed.
            let len = decompress_into(&block.data, &mut self.data).expect("our own block");
            assert_eq!(len, block.length);
            self.block = Some(block.clone());
        }
        &self.data[text.start..text.end]
    }
}

#[derive(Default)]
pub(super) struct Builder {
    products: Vec<Product>,
    pending: Vec<(i64, u64, usize)>,
    data: Vec<u8>,
}

impl Builder {
    pub(super) fn push(&mut self, id: i64, change: u64, json: &[u8]) {
        self.data.extend_from_slice(json);
        self.pending.push((id, change, self.data.len()));
        if self.data.len() >= 16 * 1024 {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let block = Arc::new(Block {
            length: self.data.len(),
            data: compress(&self.data),
        });
        let mut start = 0;
        for (id, change, end) in self.pending.drain(..) {
            let shown = Text {
                block: block.clone(),
                start,
                end,
            };
            self.products.push(Product { id, change, shown });
            start = end;
        }
        self.data.clear();
    }

    pub(super) fn finish(mut self) -> Vec<Product> {
        self.flush();
        self.products
    }
}

#[cfg(test)]
impl From<Box<RawValue>> for Text {
    fn from(value: Box<RawValue>) -> Self {
        let mut builder = Builder::default();
        builder.push(0, 0, value.get().as_bytes());
        builder.finish().pop().unwrap().shown
    }
}

#[derive(Serialize, Deserialize)]
struct Saved<T> {
    id: i64,
    change: u64,
    shown: T,
}

pub(super) fn serialize<S: Serializer>(products: &[Product], out: S) -> Result<S::Ok, S::Error> {
    let mut seq = out.serialize_seq(Some(products.len()))?;
    let mut reader = Reader::default();
    for product in products {
        let shown: &RawValue = serde_json::from_slice(reader.get(&product.shown))
            .map_err(serde::ser::Error::custom)?;
        seq.serialize_element(&Saved {
            id: product.id,
            change: product.change,
            shown,
        })?;
    }
    seq.end()
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<Product>, D::Error> {
    struct Products;
    impl<'de> Visitor<'de> for Products {
        type Value = Vec<Product>;

        fn expecting(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
            fmt.write_str("a list of products")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut builder = Builder::default();
            while let Some(row) = seq.next_element::<Saved<Box<RawValue>>>()? {
                builder.push(row.id, row.change, row.shown.get().as_bytes());
            }
            Ok(builder.finish())
        }
    }
    input.deserialize_seq(Products)
}

/// An old transaction can keep a whole batch in the comparison even when a
/// single price changes per refresh. Keep only one block for these neighbours.
#[test]
fn sparse_edits_release_previous_blocks_and_leave_unchanged_cursors_alone() {
    use super::{Held, Marks, News};

    let mut held = Held::default();
    for edited in 0..=100 {
        let mut builder = Builder::default();
        for id in 1..=100 {
            let price = if id <= edited { 121 } else { 120 };
            let shown = format!(r#"{{"id":{id},"price":{price}}}"#);
            builder.push(id, 0, shown.as_bytes());
        }
        let before = held.answer("", None).after;
        held.take(News {
            marks: Marks {
                partial: edited != 0,
                ..Default::default()
            },
            products: Some(builder.finish()),
            stock: vec![],
            shops: vec![],
            short_names: vec![],
        });
        assert_eq!(Arc::strong_count(&held.products[0].shown.block), 100);
        if edited != 0 {
            let delta = held.answer(&before, None);
            assert!(!delta.anew && !delta.more);
            assert_eq!(delta.products.len(), 1);
            let row: serde_json::Value = serde_json::from_str(delta.products[0].get()).unwrap();
            assert_eq!(row, serde_json::json!({"id": edited, "price": 121}));
        }
    }
}
