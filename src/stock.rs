//! What each shop holds, and the movements that change it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;

use serde_json::json;

use crate::clock;
use crate::db::{Connection, lock, params};
use crate::error::{ApiError, ApiResult};
use crate::layers::{Cost, Held, Layers, scale};
use crate::money;

/// What a movement belongs to.
#[derive(Clone, Copy)]
pub struct Source {
    pub shop: i64,
    pub kind: &'static str,
    pub ref_id: Option<i64>,
    /// The sale line, return line or decision about broken goods.
    pub line: Option<i64>,
    /// What the owner wrote down, when the stock was corrected by hand.
    pub adjustment: Option<i64>,
}

struct Shelf {
    held: Held,
    changed: bool,
}

/// What is known about the cost of a product: the newest goods somebody entered a cost for.
struct Known {
    latest: Option<Cost>,
    /// False when nobody entered a cost yet, and this is that of other goods that came in.
    certain: bool,
    changed: bool,
}

impl Known {
    /// Goods that came back as free say nothing. Nobody entered a cost of them.
    fn says_nothing(&self) -> bool {
        !self.certain && self.latest.is_none_or(|(_, value)| value == 0)
    }
}

/// What goods are taken to cost that nobody ever entered a cost of.
#[derive(Clone, Copy)]
pub struct Estimate {
    pub cents: i64,
    /// Nothing is like them, so it is what they were sold for.
    pub unknown: bool,
}

struct Move {
    source: Source,
    product: i64,
    qty: i64,
    value: i64,
    guessed: bool,
    estimate: Option<Estimate>,
}

/// Some products in some shops. Nobody else can move these products until the voucher is
/// saved. Changes are kept here, and `save` writes them in one go.
pub struct Stock<'a> {
    db: &'a Connection,
    user: i64,
    date: &'a str,
    /// When the goods moved.
    at: i64,
    /// By product and shop.
    shelves: BTreeMap<(i64, i64), Shelf>,
    known: BTreeMap<i64, Known>,
    moves: Vec<Move>,
}

impl<'a> Stock<'a> {
    pub fn lock(
        db: &'a Connection,
        user: i64,
        date: &'a str,
        shops: &[i64],
        products: impl IntoIterator<Item = i64>,
    ) -> ApiResult<Self> {
        let products: Vec<i64> = products.into_iter().collect();
        lock::stock(db, products.iter().copied())?;
        Self::read(db, user, date, shops, products)
    }

    /// A sale which cannot later lock more stock in this transaction.
    pub(crate) fn checkout(
        db: &'a Connection,
        user: i64,
        date: &'a str,
        shop: i64,
        holders: BTreeSet<i64>,
    ) -> ApiResult<Self> {
        let products: Vec<_> = holders.into_iter().collect();
        lock::checkout(db, shop, &products)?;
        Self::read(db, user, date, &[shop], products)
    }

    /// Takes no lock for each product, because PostgreSQL only has room for some thousand. The
    /// caller holds `lock::change_links`, and everyone who moves stock waits for that first.
    pub fn while_nobody_sells(
        db: &'a Connection,
        user: i64,
        date: &'a str,
        shops: &[i64],
        products: Vec<i64>,
    ) -> ApiResult<Self> {
        Self::read(db, user, date, shops, products)
    }

    fn read(
        db: &'a Connection,
        user: i64,
        date: &'a str,
        shops: &[i64],
        products: Vec<i64>,
    ) -> ApiResult<Self> {
        let mut stock = Self {
            db,
            user,
            date,
            at: clock::now(),
            shelves: BTreeMap::new(),
            known: BTreeMap::new(),
            moves: Vec::new(),
        };
        for &product in &products {
            for &shop in shops {
                let shelf = Shelf {
                    held: Held::default(),
                    changed: false,
                };
                stock.shelves.insert((product, shop), shelf);
            }
            let known = Known {
                latest: None,
                certain: false,
                changed: false,
            };
            stock.known.insert(product, known);
        }
        let held = db.ask(
            "SELECT product_id, shop_id, qty, value_cents, layers FROM stock
             WHERE product_id = ANY($1) AND shop_id = ANY($2)",
            params![products, shops],
            |row| {
                let held = Held::stored(row.get(2)?, row.get(3)?, &row.get::<Vec<i64>>(4)?);
                Ok(((row.get::<i64>(0)?, row.get::<i64>(1)?), held))
            },
        )?;
        let known = db.ask(
            "SELECT product_id, qty, value_cents, certain FROM known_costs
             WHERE product_id = ANY($1)",
            params![products],
            |row| {
                Ok((
                    row.get::<i64>(0)?,
                    (row.get(1)?, row.get(2)?),
                    row.get::<bool>(3)?,
                ))
            },
        )?;
        for ((product, shop), held) in held.all()? {
            stock.shelf(shop, product)?.held = held;
        }
        for (product, latest, certain) in known.all()? {
            let known = stock.known(product)?;
            (known.latest, known.certain) = (Some(latest), certain);
        }
        // Only now, because the goods may have been waited for. So whoever got them later also
        // has the later time.
        stock.at = clock::now();
        Ok(stock)
    }

    /// For goods that moved earlier than now, while the server was away.
    pub fn moved_at(&mut self, at: i64) {
        self.at = at;
    }

    fn shelf(&mut self, shop: i64, product: i64) -> ApiResult<&mut Shelf> {
        self.shelves
            .get_mut(&(product, shop))
            .ok_or_else(|| ApiError::internal("this stock is not locked"))
    }

    fn known(&mut self, product: i64) -> ApiResult<&mut Known> {
        self.known
            .get_mut(&product)
            .ok_or_else(|| ApiError::internal("this product is not locked"))
    }

    pub fn on_hand(&self, shop: i64, product: i64) -> i64 {
        self.shelves
            .get(&(product, shop))
            .map_or(0, |shelf| shelf.held.qty())
    }

    /// Cost of `qty` units that came from nobody knows where: that of the newest known goods.
    pub fn newest_cost(&mut self, product: i64, qty: i64) -> ApiResult<i64> {
        money::check_cents(self.return_value(product, qty)?)
    }

    /// An internal inventory valuation, not a price entered on a voucher.
    /// scale checks the stock bound without testing the confidential cost
    /// against the smaller limit on the amount paid back.
    pub fn return_value(&mut self, product: i64, qty: i64) -> ApiResult<i64> {
        let known = self.known(product)?.latest.ok_or_else(|| {
            ApiError::invalid("cost_unknown").with(json!({ "product_id": product }))
        })?;
        scale(known, qty)
    }

    pub fn has_known_cost(&self, product: i64) -> bool {
        self.known
            .get(&product)
            .is_some_and(|known| known.latest.is_some())
    }

    pub fn put(&mut self, source: Source, product: i64, qty: i64, value: i64) -> ApiResult<()> {
        self.put_layers(source, product, &Layers::one(qty, value), true)
    }

    /// Goods that keep the order they came in. `entered` is false for a cost nobody entered,
    /// like that of returned or free goods.
    pub fn put_layers(
        &mut self,
        source: Source,
        product: i64,
        goods: &Layers,
        entered: bool,
    ) -> ApiResult<()> {
        self.put_goods(source, product, (0, 0), goods)?;
        self.learn(product, (goods.qty(), goods.value()), entered)
    }

    fn put_goods(
        &mut self,
        source: Source,
        product: i64,
        own: Cost,
        goods: &Layers,
    ) -> ApiResult<()> {
        let (qty, value) = (goods.qty(), goods.value());
        let shelf = self.shelf(source.shop, product)?;
        let difference = shelf.held.put_back(own, goods);
        shelf.changed = true;
        // Keeps every total far inside 64 bits.
        if shelf.held.value() > money::MAX_STOCK_CENTS {
            return Err(ApiError::invalid("invalid_amount"));
        }
        self.record(source, product, qty, value);
        if difference != 0 {
            let source = Source {
                kind: "correction",
                line: None,
                ..source
            };
            self.record(source, product, 0, difference);
        }
        Ok(())
    }

    /// Goods that come back from a sale that was made before anybody entered a cost of them.
    /// What they are taken to cost teaches nothing. `own` are those of them that were never
    /// there, and what they were taken to cost.
    pub fn put_estimated(
        &mut self,
        source: Source,
        product: i64,
        own: Cost,
        goods: &Layers,
        unknown: bool,
    ) -> ApiResult<()> {
        let first = self.moves.len();
        self.put_goods(source, product, own, goods)?;
        self.moves[first].estimate = Some(Estimate {
            cents: goods.value(),
            unknown,
        });
        Ok(())
    }

    /// Goods that come back from a sale that took them off the shelf. They may have been there
    /// since the shop began, at an estimate.
    pub fn put_sold(
        &mut self,
        source: Source,
        product: i64,
        own: Cost,
        goods: &Layers,
    ) -> ApiResult<()> {
        if goods.value() > 0
            && !self.known(product)?.certain
            && self.began_with_estimate(product)?
        {
            return self.put_estimated(source, product, own, goods, false);
        }
        self.put_layers(source, product, goods, false)
    }

    /// What was here before this system, and nobody knows the cost of.
    pub fn open_estimated(
        &mut self,
        source: Source,
        product: i64,
        qty: i64,
        estimate: Estimate,
    ) -> ApiResult<()> {
        let first = self.moves.len();
        let goods = Layers::one(qty, estimate.cents);
        self.put_estimated(source, product, (0, 0), &goods, estimate.unknown)?;
        self.moves[first].guessed = true;
        Ok(())
    }

    /// Like `put_layers` with an entered cost, for goods that take their cost from others that
    /// are here. If those began without one, so do these.
    pub fn put_like(
        &mut self,
        source: Source,
        from: i64,
        product: i64,
        goods: &Layers,
    ) -> ApiResult<()> {
        if goods.value() == 0 || !self.began_with_estimate(from)? {
            return self.put_layers(source, product, goods, true);
        }
        let first = self.moves.len();
        self.put_estimated(source, product, (0, 0), goods, false)?;
        self.moves[first].guessed = source.kind == "opening";
        Ok(())
    }

    /// Whether some of these goods were here before this system without anybody knowing their
    /// cost, or are pieces of such.
    fn began_with_estimate(&self, product: i64) -> ApiResult<bool> {
        Ok(self.db.exists(
            "SELECT 1 FROM stock_moves
             WHERE product_id = $1 AND kind = 'opening' AND guessed AND estimated_cents IS NOT NULL",
            [product],
        )?)
    }

    /// Goods that were here already, or in another shop, and only changed places. If nobody knows
    /// a cost of the product they came `from`, what they are worth is an estimate. They teach
    /// nothing then.
    pub fn put_moved(
        &mut self,
        source: Source,
        from: i64,
        product: i64,
        goods: &Layers,
        entered: bool,
    ) -> ApiResult<()> {
        if entered && self.began_with_estimate(from)? {
            return self.put_like(source, from, product, goods);
        }
        if goods.value() > 0 && self.known(from)?.says_nothing() {
            return self.put_estimated(source, product, (0, 0), goods, false);
        }
        self.put_layers(source, product, goods, entered)
    }

    /// Remembers what goods that came in cost. Without an entered cost they only count while
    /// nothing better is known.
    fn learn(&mut self, product: i64, cost: Cost, entered: bool) -> ApiResult<()> {
        let certain = entered && cost.1 > 0;
        let known = self.known(product)?;
        if certain || !known.certain {
            *known = Known {
                latest: Some(cost),
                certain,
                changed: true,
            };
        }
        Ok(())
    }

    /// Takes the oldest goods out. Refuses to go below zero.
    pub fn take(&mut self, source: Source, product: i64, qty: i64) -> ApiResult<Layers> {
        self.check_available(source.shop, product, qty)?;
        let (taken, _) = self.take_from_shelf(source.shop, product, qty, None)?;
        self.record(source, product, -qty, -taken.value());
        Ok(taken)
    }

    /// Packs that were sold without being there come out of the pieces instead. While nobody
    /// knows what a piece costs, they are taken to cost the same as before.
    pub fn pass_below_zero(
        &mut self,
        source: Source,
        pack: i64,
        base: i64,
        pieces: i64,
    ) -> ApiResult<()> {
        let held = &self.shelf(source.shop, pack)?.held;
        let (packs, cents) = (-held.qty(), -held.value());
        let before = Estimate {
            cents,
            unknown: false,
        };
        let before = (cents > 0).then_some(before);
        let (taken, used) = self.take_from_shelf(source.shop, base, pieces, before)?;
        self.record(source, base, -pieces, -taken.value());
        if used.is_none() {
            let goods = Layers::one(packs, taken.value());
            return self.put_like(source, base, pack, &goods);
        }
        let last = self.moves.len() - 1;
        self.moves[last].estimate = used;
        self.put_estimated(
            source,
            pack,
            (0, 0),
            &Layers::one(packs, taken.value()),
            false,
        )
    }

    /// Goods that another program sold before anybody entered them, and what they are taken to
    /// cost. What comes in next is taken for them first. An `estimate` teaches nothing.
    pub fn open_below_zero(
        &mut self,
        source: Source,
        product: i64,
        cost: Cost,
        estimate: Option<Estimate>,
    ) -> ApiResult<()> {
        let cost = (cost.0, estimate.map_or(cost.1, |estimate| estimate.cents));
        let shelf = self.shelf(source.shop, product)?;
        let taken = shelf.held.take(cost.0, || Some(cost))?;
        shelf.changed = true;
        self.record(source, product, -cost.0, -taken.value());
        if let Some(step) = self.moves.last_mut() {
            step.guessed = true;
            step.estimate = estimate;
        }
        if estimate.is_some() {
            return Ok(());
        }
        self.learn(product, cost, true)
    }

    /// `estimate` is for all of `qty`, and comes back if some of them cost by it.
    fn take_from_shelf(
        &mut self,
        shop: i64,
        product: i64,
        qty: i64,
        estimate: Option<Estimate>,
    ) -> ApiResult<(Layers, Option<Estimate>)> {
        let known = self.known(product)?;
        let estimate = estimate.filter(|_| known.says_nothing());
        let cost = match estimate {
            Some(estimate) => Some((qty, estimate.cents)),
            None => known.latest,
        };
        let shelf = self.shelf(shop, product)?;
        let short = shelf.held.qty() < qty;
        let taken = shelf.held.take(qty, || cost)?;
        shelf.changed = true;
        Ok((taken, estimate.filter(|_| short)))
    }

    /// Whether goods of this product go below zero here that nobody knows the cost of.
    pub(crate) fn needs_estimate(&self, shop: i64, product: i64, qty: i64) -> bool {
        self.on_hand(shop, product) < qty
            && self.known.get(&product).is_some_and(Known::says_nothing)
    }

    fn check_available(&self, shop: i64, product: i64, qty: i64) -> ApiResult<()> {
        let on_hand = self.on_hand(shop, product);
        if on_hand < qty {
            return Err(ApiError::conflict("not_enough_stock")
                .with(json!({ "product_id": product, "on_hand": on_hand })));
        }
        Ok(())
    }

    /// The sale inserts movements directly from its lines. Return their cost, whether it is
    /// estimated, and whether this line took the shelf below zero for the first time.
    pub(crate) fn sell(
        &mut self,
        shop: i64,
        product: i64,
        qty: i64,
        below_zero: bool,
        estimate: Option<Estimate>,
    ) -> ApiResult<(i64, Option<Estimate>, bool)> {
        let crossed = if below_zero {
            let on_hand = self.on_hand(shop, product);
            on_hand >= 0 && on_hand < qty
        } else {
            // Several lines may draw from the same piece code.
            self.check_available(shop, product, qty)?;
            false
        };
        let (taken, estimate) = self.take_from_shelf(shop, product, qty, estimate)?;
        Ok((taken.value(), estimate, crossed))
    }

    /// Only the movement. `replace` has to follow.
    pub fn record(&mut self, source: Source, product: i64, qty: i64, value: i64) {
        self.moves.push(Move {
            source,
            product,
            qty,
            value,
            guessed: false,
            estimate: None,
        });
    }

    /// Goods that somebody found and knows no cost for. They cost as much as the newest known
    /// ones. `costs` works that out again when a purchase turns out to be wrong.
    pub fn put_found(&mut self, source: Source, product: i64, qty: i64) -> ApiResult<()> {
        let goods = Layers::one(qty, self.newest_cost(product, qty)?);
        let first = self.moves.len();
        self.put_layers(source, product, &goods, false)?;
        self.moves[first].guessed = true;
        Ok(())
    }

    /// Sets what a shop holds, as worked out from the history.
    pub fn replace(&mut self, shop: i64, product: i64, held: Held) -> ApiResult<()> {
        *self.shelf(shop, product)? = Shelf {
            held,
            changed: true,
        };
        Ok(())
    }

    /// Sets what is known about the cost of a product, as worked out from the history.
    pub fn know(&mut self, product: i64, latest: Option<Cost>, certain: bool) -> ApiResult<()> {
        *self.known(product)? = Known {
            latest,
            certain,
            changed: true,
        };
        Ok(())
    }

    /// Writes the changes so far. A mistake in them shows at the latest when the voucher ends.
    pub fn save(&mut self) -> ApiResult<()> {
        self.save_shelves()?;
        self.save_known()?;
        self.save_moves()
    }

    /// Save before taking the shop counter. The movement time is the one
    /// recorded after locking stock, or the supplied offline time.
    pub(crate) fn finish_sale(mut self) -> ApiResult<i64> {
        self.save_shelves()?;
        Ok(self.at)
    }

    fn save_shelves(&mut self) -> ApiResult<()> {
        let (mut shops, mut products) = (Vec::new(), Vec::new());
        let (mut quantities, mut values, mut layers) = (Vec::new(), Vec::new(), Vec::new());
        for (&(product, shop), shelf) in &mut self.shelves {
            if std::mem::take(&mut shelf.changed) {
                shops.push(shop);
                products.push(product);
                quantities.push(shelf.held.qty());
                values.push(shelf.held.value());
                // As text, because the lists in one array cannot differ in length.
                let mut text = String::from("{");
                for (qty, value) in shelf.held.layers.iter() {
                    if text.len() > 1 {
                        text.push(',');
                    }
                    write!(text, "{qty},{value}").map_err(ApiError::internal)?;
                }
                text.push('}');
                layers.push(text);
            }
        }
        if shops.is_empty() {
            return Ok(());
        }
        self.db.later(
            "INSERT INTO stock (shop_id, product_id, qty, value_cents, layers)
             SELECT shop, product, qty, value, layers::BIGINT[]
             FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[], $4::BIGINT[], $5::TEXT[])
                 AS s(shop, product, qty, value, layers)
             ON CONFLICT (product_id, shop_id) DO UPDATE SET qty = excluded.qty,
                 value_cents = excluded.value_cents, layers = excluded.layers,
                 last_move = CASE WHEN stock.qty = excluded.qty THEN stock.last_move
                                  ELSE excluded.last_move END",
            params![shops, products, quantities, values, layers],
        )?;
        Ok(())
    }

    fn save_known(&mut self) -> ApiResult<()> {
        let (mut unknown, mut products) = (Vec::new(), Vec::new());
        let (mut quantities, mut values, mut certain) = (Vec::new(), Vec::new(), Vec::new());
        for (&product, known) in &mut self.known {
            if !std::mem::take(&mut known.changed) {
                continue;
            }
            let Some((qty, value)) = known.latest else {
                unknown.push(product);
                continue;
            };
            products.push(product);
            quantities.push(qty);
            values.push(value);
            certain.push(known.certain);
        }
        if !unknown.is_empty() {
            self.db.later(
                "DELETE FROM known_costs WHERE product_id = ANY($1)",
                [unknown],
            )?;
        }
        if !products.is_empty() {
            self.db.later(
                "INSERT INTO known_costs (product_id, qty, value_cents, certain)
                 SELECT * FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::BIGINT[], $4::BOOLEAN[])
                 ON CONFLICT (product_id) DO UPDATE SET qty = excluded.qty,
                     value_cents = excluded.value_cents, certain = excluded.certain",
                params![products, quantities, values, certain],
            )?;
        }
        Ok(())
    }

    fn save_moves(&mut self) -> ApiResult<()> {
        let moves = std::mem::take(&mut self.moves);
        if moves.is_empty() {
            return Ok(());
        }
        let numbers = |of: fn(&Move) -> i64| moves.iter().map(of).collect::<Vec<i64>>();
        let maybe = |of: fn(&Move) -> Option<i64>| moves.iter().map(of).collect::<Vec<_>>();
        let kinds: Vec<&str> = moves.iter().map(|step| step.source.kind).collect();
        self.db.later(
            "INSERT INTO stock_moves (shop_id, product_id, business_date, kind, ref_id, line_id,
                                      qty, value_cents, user_id, guessed, created_at,
                                      adjustment_id, estimated_cents, cost_unknown)
             SELECT m.shop, m.product, $8, m.kind, m.ref, m.line, m.qty, m.value, $9, m.guessed,
                    $11, m.adjustment, m.estimated, m.unknown
             FROM UNNEST($1::BIGINT[], $2::BIGINT[], $3::TEXT[], $4::BIGINT[], $5::BIGINT[],
                         $6::BIGINT[], $7::BIGINT[], $10::BOOLEAN[],
                         $12::BIGINT[], $13::BIGINT[], $14::BOOLEAN[]) WITH ORDINALITY
                 AS m(shop, product, kind, ref, line, qty, value, guessed, adjustment, estimated,
                      unknown, position)
             ORDER BY m.position",
            params![
                numbers(|step| step.source.shop),
                numbers(|step| step.product),
                kinds,
                maybe(|step| step.source.ref_id),
                maybe(|step| step.source.line),
                numbers(|step| step.qty),
                numbers(|step| step.value),
                self.date,
                self.user,
                moves.iter().map(|step| step.guessed).collect::<Vec<bool>>(),
                self.at,
                maybe(|step| step.source.adjustment),
                maybe(|step| step.estimate.map(|estimate| estimate.cents)),
                (moves
                    .iter()
                    .map(|step| step.estimate.is_some_and(|estimate| estimate.unknown)))
                .collect::<Vec<bool>>()
            ],
        )?;
        Ok(())
    }
}

/// The newest change to the quantity here or to the meaning of the scanned
/// code. Both use stock_changes. A link can change even on an empty shelf.
pub fn count_marks(db: &Connection, shop: i64, products: &[i64]) -> ApiResult<HashMap<i64, i64>> {
    let found = db.query(
        "SELECT p.id, GREATEST(p.count_from, s.last_move)
         FROM products p LEFT JOIN stock s
           ON s.product_id = COALESCE(p.base_product_id, p.id) AND s.shop_id = $2
         WHERE p.id = ANY($1)",
        params![products, shop],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(found.into_iter().collect())
}
