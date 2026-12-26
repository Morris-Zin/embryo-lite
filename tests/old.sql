-- Made-up shops in a database of version 26, for tests/upgrades.rs. Never changed by hand.
CREATE FUNCTION public.expense_voided() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    UPDATE day_totals SET expenses_cents = expenses_cents - NEW.amount_cents
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
    RETURN NULL;
END $$;
CREATE FUNCTION public.expenses_added() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, expenses_cents)
    SELECT shop_id, business_date, SUM(amount_cents) FROM added GROUP BY shop_id, business_date
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        expenses_cents = t.expenses_cents + excluded.expenses_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.product_revised() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    IF TG_OP = 'UPDATE' AND NEW IS NOT DISTINCT FROM OLD THEN
        RETURN NEW;
    END IF;
    -- One change to the product list at a time (number -2 in db.rs). Otherwise a lower
    -- version could be saved after a higher one, and nobody would notice it.
    PERFORM pg_advisory_xact_lock(-2);
    NEW.version = nextval('product_versions');
    RETURN NEW;
END $$;
CREATE FUNCTION public.purchase_return_added() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, supplier_returns_cents)
    VALUES (NEW.shop_id, NEW.business_date, NEW.total_cents)
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        supplier_returns_cents = t.supplier_returns_cents + excluded.supplier_returns_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.purchase_return_voided() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, supplier_returns_cents)
    VALUES (NEW.shop_id, NEW.voided_on, -NEW.total_cents)
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        supplier_returns_cents = t.supplier_returns_cents + excluded.supplier_returns_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.purchase_undone() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    UPDATE arrivals SET purchase_id = NULL WHERE purchase_id = NEW.id;
    RETURN NULL;
END $$;
CREATE FUNCTION public.receipt_unmatched() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    undone BIGINT;
BEGIN
    SELECT match_id INTO undone FROM bank_match_items WHERE receipt_id = NEW.id AND active;
    IF FOUND THEN
        UPDATE bank_matches SET undone_at = EXTRACT(EPOCH FROM clock_timestamp())::BIGINT,
               undone_reason = 'payment_undone'
        WHERE id = undone AND undone_at IS NULL;
        UPDATE bank_match_items SET active = false WHERE match_id = undone;
    END IF;
    RETURN NULL;
END $$;
CREATE FUNCTION public.receipt_voided() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    UPDATE day_totals SET receipts_cents = receipts_cents - NEW.amount_cents
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
    RETURN NULL;
END $$;
CREATE FUNCTION public.receipts_added() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, receipts_cents)
    SELECT shop_id, business_date, SUM(amount_cents) FROM added GROUP BY shop_id, business_date
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        receipts_cents = t.receipts_cents + excluded.receipts_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.record_changed() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    IF NEW IS DISTINCT FROM OLD THEN
        NEW.version = OLD.version + 1;
    END IF;
    RETURN NEW;
END $$;
CREATE FUNCTION public.returns_added() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, returns_cents, refunds_cents)
    SELECT shop_id, business_date, SUM(total_cents), SUM(refund_cents)
    FROM added GROUP BY shop_id, business_date
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        returns_cents = t.returns_cents + excluded.returns_cents,
        refunds_cents = t.refunds_cents + excluded.refunds_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.sale_owes() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    UPDATE day_totals SET
        sales_cents = sales_cents + NEW.total_cents - OLD.total_cents,
        due_cents = due_cents + (NEW.total_cents - NEW.paid_cents - NEW.credited_cents)
                              - (OLD.total_cents - OLD.paid_cents - OLD.credited_cents),
        paid_cents = paid_cents + NEW.paid_cents - OLD.paid_cents
    WHERE shop_id = NEW.shop_id AND business_date = NEW.business_date;
    RETURN NULL;
END $$;
CREATE FUNCTION public.sales_added() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, vouchers, sales_cents, due_cents,
                                 paid_cents, discounts_cents)
    SELECT shop_id, business_date, COUNT(*), SUM(total_cents),
           SUM(total_cents - paid_cents - credited_cents), SUM(paid_cents), SUM(discount_cents)
    FROM added WHERE NOT old_debt GROUP BY shop_id, business_date
    ON CONFLICT (shop_id, business_date) DO UPDATE SET vouchers = t.vouchers + excluded.vouchers,
        sales_cents = t.sales_cents + excluded.sales_cents,
        due_cents = t.due_cents + excluded.due_cents,
        paid_cents = t.paid_cents + excluded.paid_cents,
        discounts_cents = t.discounts_cents + excluded.discounts_cents;
    RETURN NULL;
END $$;
CREATE FUNCTION public.stock_value_moved() RETURNS trigger
    LANGUAGE plpgsql
    AS $$ BEGIN
    INSERT INTO day_totals AS t (shop_id, business_date, sold_qty, sold_cost_cents,
                                 returned_cost_cents, counts_cents, corrections_cents,
                                 supplier_returns_cents)
    SELECT shop_id, business_date,
           COALESCE(-SUM(qty) FILTER (WHERE kind = 'sale'), 0),
           COALESCE(-SUM(value_cents) FILTER (WHERE kind = 'sale'), 0),
           COALESCE(SUM(value_cents) FILTER (WHERE kind = 'return'), 0),
           COALESCE(SUM(value_cents) FILTER (WHERE kind = 'count'), 0),
           COALESCE(SUM(value_cents) FILTER (WHERE kind = 'correction'), 0),
           COALESCE(SUM(value_cents) FILTER (WHERE kind = 'purchase_return'), 0)
    FROM added WHERE kind IN ('sale', 'return', 'count', 'correction', 'purchase_return')
    GROUP BY shop_id, business_date ORDER BY shop_id
    ON CONFLICT (shop_id, business_date) DO UPDATE SET
        sold_qty = t.sold_qty + excluded.sold_qty,
        sold_cost_cents = t.sold_cost_cents + excluded.sold_cost_cents,
        returned_cost_cents = t.returned_cost_cents + excluded.returned_cost_cents,
        counts_cents = t.counts_cents + excluded.counts_cents,
        corrections_cents = t.corrections_cents + excluded.corrections_cents,
        supplier_returns_cents = t.supplier_returns_cents + excluded.supplier_returns_cents;
    RETURN NULL;
END $$;
CREATE TABLE public.activity (
    id bigint NOT NULL,
    at bigint NOT NULL,
    user_id bigint NOT NULL,
    shop_id bigint,
    kind text NOT NULL,
    ref_id bigint,
    label text,
    about text,
    amount_cents bigint,
    detail json,
    unusual text[],
    CONSTRAINT activity_unusual_check CHECK ((unusual <> '{}'::text[]))
);
ALTER TABLE public.activity ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.activity_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.agent_calls (
    id bigint NOT NULL,
    agent_id bigint NOT NULL,
    at bigint NOT NULL,
    tool text NOT NULL,
    arguments text NOT NULL
);
ALTER TABLE public.agent_calls ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.agent_calls_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.agent_codes (
    code_hash text NOT NULL,
    agent_id bigint NOT NULL,
    shop_id bigint,
    client_id text NOT NULL,
    redirect_uri text NOT NULL,
    challenge text NOT NULL,
    expires_at bigint NOT NULL
);
CREATE TABLE public.agent_tokens (
    token_hash text NOT NULL,
    agent_id bigint NOT NULL,
    shop_id bigint,
    expires_at bigint NOT NULL,
    client_id text,
    refresh_hash text,
    sign_in text,
    follows text,
    refreshed_at bigint
);
CREATE TABLE public.agents (
    id bigint NOT NULL,
    user_id bigint NOT NULL,
    name text NOT NULL,
    sees_vouchers boolean NOT NULL,
    sees_money boolean NOT NULL,
    prepares boolean NOT NULL,
    has_key boolean NOT NULL,
    created_at bigint NOT NULL,
    expires_at bigint NOT NULL,
    ended_at bigint
);
ALTER TABLE public.agents ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.agents_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.arrivals (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    supplier_id bigint,
    supplier_name text,
    transfer_id bigint,
    purchase_id bigint,
    brought_by bigint,
    photo text,
    note text NOT NULL,
    cancelled_reason text,
    cancelled_by bigint,
    CONSTRAINT arrivals_check CHECK ((num_nonnulls(supplier_id, supplier_name, transfer_id) = 1)),
    CONSTRAINT arrivals_check1 CHECK (((purchase_id IS NULL) OR ((transfer_id IS NULL) AND (cancelled_reason IS NULL)))),
    CONSTRAINT arrivals_check2 CHECK (((cancelled_reason IS NULL) = (cancelled_by IS NULL)))
);
ALTER TABLE public.arrivals ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.arrivals_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.attendance (
    id bigint NOT NULL,
    person_id bigint NOT NULL,
    business_date date NOT NULL,
    shop_id bigint NOT NULL,
    came_at bigint,
    left_at bigint,
    asked_at bigint,
    CONSTRAINT attendance_check CHECK ((left_at >= came_at)),
    CONSTRAINT attendance_check1 CHECK (((came_at IS NOT NULL) OR ((left_at IS NULL) AND (asked_at IS NULL)))),
    CONSTRAINT attendance_check2 CHECK (((left_at IS NULL) OR (asked_at IS NULL)))
);
CREATE TABLE public.attendance_events (
    id bigint NOT NULL,
    attendance_id bigint NOT NULL,
    kind text NOT NULL,
    at bigint,
    shop_id bigint NOT NULL,
    note text NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    CONSTRAINT attendance_events_kind_check CHECK ((kind = ANY (ARRAY['came'::text, 'left'::text, 'asked'::text, 'allowed'::text, 'refused'::text, 'absent'::text, 'corrected_came'::text, 'corrected_left'::text, 'late_came'::text, 'late_left'::text])))
);
ALTER TABLE public.attendance_events ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.attendance_events_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE public.attendance ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.attendance_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.bank_accounts (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    method_id bigint NOT NULL,
    name text NOT NULL,
    since date NOT NULL,
    until date,
    CONSTRAINT bank_accounts_check CHECK ((until >= since))
);
ALTER TABLE public.bank_accounts ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.bank_accounts_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.bank_imports (
    id bigint NOT NULL,
    account_id bigint NOT NULL,
    from_at bigint NOT NULL,
    to_at bigint NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    undone_by bigint,
    undone_reason text,
    CONSTRAINT bank_imports_check CHECK ((to_at >= from_at)),
    CONSTRAINT bank_imports_check1 CHECK (((undone_by IS NULL) = (undone_reason IS NULL)))
);
ALTER TABLE public.bank_imports ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.bank_imports_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.bank_lines (
    id bigint NOT NULL,
    account_id bigint NOT NULL,
    at bigint NOT NULL,
    business_date date NOT NULL,
    amount_cents bigint NOT NULL,
    sender text NOT NULL,
    reference text NOT NULL,
    mark text NOT NULL,
    nth bigint NOT NULL,
    import_id bigint,
    CONSTRAINT bank_lines_amount_cents_check CHECK ((amount_cents > 0))
);
ALTER TABLE public.bank_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.bank_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.bank_match_items (
    match_id bigint NOT NULL,
    receipt_id bigint,
    line_id bigint,
    active boolean DEFAULT true NOT NULL,
    CONSTRAINT bank_match_items_check CHECK ((num_nonnulls(receipt_id, line_id) = 1))
);
CREATE TABLE public.bank_matches (
    id bigint NOT NULL,
    kind text NOT NULL,
    user_id bigint,
    reason text,
    created_at bigint NOT NULL,
    undone_at bigint,
    undone_by bigint,
    undone_reason text,
    CONSTRAINT bank_matches_check CHECK (((kind <> 'explained'::text) OR (reason IS NOT NULL))),
    CONSTRAINT bank_matches_check1 CHECK (((undone_at IS NULL) = (undone_reason IS NULL))),
    CONSTRAINT bank_matches_kind_check CHECK ((kind = ANY (ARRAY['exact'::text, 'by_hand'::text, 'explained'::text])))
);
ALTER TABLE public.bank_matches ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.bank_matches_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE VIEW public.bank_money AS
 SELECT l.id,
    a.method_id,
    l.account_id,
    a.name AS account,
    l.business_date,
    l.at,
    l.amount_cents,
    l.sender,
    l.reference
   FROM (public.bank_lines l
     JOIN public.bank_accounts a ON ((a.id = l.account_id)))
  WHERE (l.import_id IS NOT NULL);
CREATE TABLE public.broken_checks (
    id bigint NOT NULL,
    return_line_id bigint NOT NULL,
    outcome text NOT NULL,
    qty bigint NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    to_shop_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    CONSTRAINT broken_checks_check CHECK (((outcome = 'good'::text) = (to_shop_id IS NOT NULL))),
    CONSTRAINT broken_checks_outcome_check CHECK ((outcome = ANY (ARRAY['damaged'::text, 'good'::text, 'missing'::text]))),
    CONSTRAINT broken_checks_qty_check CHECK ((qty > 0))
);
ALTER TABLE public.broken_checks ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.broken_checks_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.cash_counts (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    counted_cents bigint NOT NULL,
    expected_cents bigint NOT NULL,
    opening_cents bigint NOT NULL,
    allowed_cents bigint NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    accepted_by bigint,
    accepted_reason text,
    accepted_cents bigint,
    accepted_at bigint,
    CONSTRAINT cash_counts_counted_cents_check CHECK ((counted_cents >= 0))
);
ALTER TABLE public.cash_counts ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.cash_counts_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.cash_moves (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    from_shop_id bigint,
    to_shop_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    amount_cents bigint NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    box boolean DEFAULT false NOT NULL,
    CONSTRAINT cash_moves_amount_cents_check CHECK ((amount_cents > 0)),
    CONSTRAINT cash_moves_check CHECK ((from_shop_id IS DISTINCT FROM to_shop_id)),
    CONSTRAINT cash_moves_check1 CHECK (((NOT box) OR (from_shop_id IS NULL) OR (to_shop_id IS NULL)))
);
ALTER TABLE public.cash_moves ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.cash_moves_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.counters (
    shop_id bigint NOT NULL,
    kind text NOT NULL,
    last bigint NOT NULL
)
WITH (fillfactor='50');
CREATE TABLE public.customer_group_members (
    group_id bigint NOT NULL,
    customer_id bigint NOT NULL
);
CREATE TABLE public.customer_groups (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    shop_id bigint NOT NULL,
    name text NOT NULL,
    active boolean DEFAULT true NOT NULL
);
ALTER TABLE public.customer_groups ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.customer_groups_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.customers (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    name text NOT NULL,
    phone text NOT NULL,
    address text DEFAULT ''::text NOT NULL,
    viber text,
    search_text text NOT NULL,
    price_level bigint,
    gate text,
    gate_address text,
    gate_opens text,
    gate_closes text,
    credit_limit_cents bigint,
    CONSTRAINT customers_credit_limit_cents_check CHECK ((credit_limit_cents >= 0)),
    CONSTRAINT customers_price_level_check CHECK (((price_level >= 1) AND (price_level <= 5)))
);
ALTER TABLE public.customers ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.customers_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.day_totals (
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    vouchers bigint DEFAULT 0 NOT NULL,
    sales_cents bigint DEFAULT 0 NOT NULL,
    due_cents bigint DEFAULT 0 NOT NULL,
    paid_cents bigint DEFAULT 0 NOT NULL,
    returns_cents bigint DEFAULT 0 NOT NULL,
    refunds_cents bigint DEFAULT 0 NOT NULL,
    receipts_cents bigint DEFAULT 0 NOT NULL,
    expenses_cents bigint DEFAULT 0 NOT NULL,
    discounts_cents bigint DEFAULT 0 NOT NULL,
    sold_qty bigint DEFAULT 0 NOT NULL,
    sold_cost_cents bigint DEFAULT 0 NOT NULL,
    returned_cost_cents bigint DEFAULT 0 NOT NULL,
    counts_cents bigint DEFAULT 0 NOT NULL,
    corrections_cents bigint DEFAULT 0 NOT NULL,
    supplier_returns_cents bigint DEFAULT 0 NOT NULL
)
WITH (fillfactor='50');
CREATE TABLE public.deliveries (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    person_id bigint NOT NULL,
    note text NOT NULL,
    delivered_at bigint,
    cancelled_reason text,
    cancelled_by bigint,
    CONSTRAINT deliveries_check CHECK (((delivered_at IS NULL) OR (cancelled_reason IS NULL))),
    CONSTRAINT deliveries_check1 CHECK (((cancelled_reason IS NULL) = (cancelled_by IS NULL)))
);
ALTER TABLE public.deliveries ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.deliveries_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.delivery_orders (
    delivery_id bigint NOT NULL,
    order_id bigint NOT NULL,
    came_back boolean DEFAULT false NOT NULL
);
CREATE TABLE public.delivery_photos (
    id bigint NOT NULL,
    delivery_id bigint NOT NULL,
    photo text NOT NULL
);
ALTER TABLE public.delivery_photos ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.delivery_photos_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.expenses (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    category text NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    amount_cents bigint NOT NULL,
    method_id bigint NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    CONSTRAINT expenses_amount_cents_check CHECK ((amount_cents > 0))
);
ALTER TABLE public.expenses ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.expenses_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.known_costs (
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    value_cents bigint NOT NULL,
    certain boolean NOT NULL,
    CONSTRAINT known_costs_qty_check CHECK ((qty > 0)),
    CONSTRAINT known_costs_value_cents_check CHECK ((value_cents >= 0))
);
CREATE TABLE public.late_scans (
    id bigint NOT NULL,
    person_id bigint NOT NULL,
    shop_id bigint NOT NULL,
    leaving boolean NOT NULL,
    at bigint NOT NULL,
    clock_sure boolean NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    accepted boolean,
    answered_by bigint,
    answered_at bigint,
    event_id bigint,
    CONSTRAINT late_scans_check CHECK (((accepted IS NULL) = (answered_by IS NULL))),
    CONSTRAINT late_scans_check1 CHECK (((accepted IS NULL) = (answered_at IS NULL)))
);
ALTER TABLE public.late_scans ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.late_scans_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.payment_methods (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    name text NOT NULL,
    cash boolean DEFAULT false NOT NULL,
    active boolean DEFAULT true NOT NULL,
    box boolean DEFAULT false NOT NULL,
    CONSTRAINT payment_methods_check CHECK ((NOT (cash AND box)))
);
CREATE TABLE public.purchases (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    supplier_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    goods_cents bigint NOT NULL,
    freight_cents bigint NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    discount_cents bigint DEFAULT 0 NOT NULL,
    remark text,
    paid_cents bigint DEFAULT 0 NOT NULL,
    credited_cents bigint DEFAULT 0 NOT NULL,
    freight_method_id bigint NOT NULL,
    freight_date date NOT NULL,
    old_debt boolean DEFAULT false NOT NULL,
    CONSTRAINT purchases_check CHECK (((paid_cents + credited_cents) <= goods_cents)),
    CONSTRAINT purchases_credited_cents_check CHECK ((credited_cents >= 0)),
    CONSTRAINT purchases_discount_cents_check CHECK ((discount_cents >= 0)),
    CONSTRAINT purchases_paid_cents_check CHECK ((paid_cents >= 0))
);
CREATE TABLE public.receipts (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    sale_id bigint,
    customer_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    amount_cents bigint NOT NULL,
    method_id bigint NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    CONSTRAINT receipts_amount_cents_check CHECK ((amount_cents > 0)),
    CONSTRAINT receipts_check CHECK ((num_nonnulls(sale_id, customer_id) = 1))
);
CREATE TABLE public.sale_returns (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    sale_id bigint,
    customer_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    total_cents bigint NOT NULL,
    cost_cents bigint NOT NULL,
    refund_cents bigint NOT NULL,
    refund_method_id bigint NOT NULL
);
CREATE TABLE public.supplier_payments (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    purchase_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    amount_cents bigint NOT NULL,
    method_id bigint NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    CONSTRAINT supplier_payments_amount_cents_check CHECK ((amount_cents > 0))
);
CREATE TABLE public.supplier_refunds (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    return_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    amount_cents bigint NOT NULL,
    method_id bigint NOT NULL,
    voided boolean DEFAULT false NOT NULL,
    CONSTRAINT supplier_refunds_amount_cents_check CHECK ((amount_cents > 0))
);
CREATE VIEW public.money_moves AS
 SELECT receipts.shop_id,
    receipts.business_date,
    receipts.method_id,
    'receipt'::text AS kind,
    receipts.amount_cents
   FROM public.receipts
  WHERE (NOT receipts.voided)
UNION ALL
 SELECT sale_returns.shop_id,
    sale_returns.business_date,
    sale_returns.refund_method_id AS method_id,
    'refund'::text AS kind,
    (- sale_returns.refund_cents) AS amount_cents
   FROM public.sale_returns
  WHERE (sale_returns.refund_cents > 0)
UNION ALL
 SELECT expenses.shop_id,
    expenses.business_date,
    expenses.method_id,
    'expense'::text AS kind,
    (- expenses.amount_cents) AS amount_cents
   FROM public.expenses
  WHERE (NOT expenses.voided)
UNION ALL
 SELECT supplier_payments.shop_id,
    supplier_payments.business_date,
    supplier_payments.method_id,
    'supplier'::text AS kind,
    (- supplier_payments.amount_cents) AS amount_cents
   FROM public.supplier_payments
  WHERE (NOT supplier_payments.voided)
UNION ALL
 SELECT supplier_refunds.shop_id,
    supplier_refunds.business_date,
    supplier_refunds.method_id,
    'supplier_refund'::text AS kind,
    supplier_refunds.amount_cents
   FROM public.supplier_refunds
  WHERE (NOT supplier_refunds.voided)
UNION ALL
 SELECT purchases.shop_id,
    purchases.freight_date AS business_date,
    purchases.freight_method_id AS method_id,
    'freight'::text AS kind,
    (- purchases.freight_cents) AS amount_cents
   FROM public.purchases
  WHERE ((NOT purchases.voided) AND (purchases.freight_cents > 0))
UNION ALL
 SELECT c.from_shop_id AS shop_id,
    c.business_date,
    m.id AS method_id,
    'moved'::text AS kind,
    (- c.amount_cents) AS amount_cents
   FROM (public.cash_moves c
     JOIN public.payment_methods m ON (m.cash))
  WHERE ((NOT c.voided) AND (c.from_shop_id IS NOT NULL))
UNION ALL
 SELECT c.to_shop_id AS shop_id,
    c.business_date,
    m.id AS method_id,
    'moved'::text AS kind,
    c.amount_cents
   FROM (public.cash_moves c
     JOIN public.payment_methods m ON (m.cash))
  WHERE ((NOT c.voided) AND (c.to_shop_id IS NOT NULL))
UNION ALL
 SELECT c.shop_id,
    c.business_date,
    m.id AS method_id,
    'moved'::text AS kind,
        CASE
            WHEN (c.from_shop_id IS NULL) THEN (- c.amount_cents)
            ELSE c.amount_cents
        END AS amount_cents
   FROM (public.cash_moves c
     JOIN public.payment_methods m ON (m.box))
  WHERE ((NOT c.voided) AND c.box);
CREATE TABLE public.new_book_customers (
    book_id bigint NOT NULL,
    customer_id bigint NOT NULL,
    added_at bigint NOT NULL,
    told_at bigint,
    told_by bigint,
    answer text,
    qty bigint,
    note text DEFAULT ''::text NOT NULL,
    answers bigint DEFAULT 0 NOT NULL,
    answered_at bigint,
    answered_by bigint,
    order_id bigint,
    CONSTRAINT new_book_customers_answer_check CHECK ((answer = ANY (ARRAY['order'::text, 'later'::text, 'no'::text]))),
    CONSTRAINT new_book_customers_check CHECK (((told_at IS NULL) = (told_by IS NULL))),
    CONSTRAINT new_book_customers_check1 CHECK (((answered_at IS NULL) = (answered_by IS NULL))),
    CONSTRAINT new_book_customers_check2 CHECK (((NOT (answer IS DISTINCT FROM 'order'::text)) = (qty IS NOT NULL))),
    CONSTRAINT new_book_customers_check3 CHECK (((order_id IS NULL) OR (qty IS NOT NULL))),
    CONSTRAINT new_book_customers_qty_check CHECK ((qty > 0))
);
CREATE TABLE public.new_books (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    name text NOT NULL,
    about text NOT NULL,
    message text NOT NULL,
    price_cents bigint,
    expected_on date,
    product_id bigint,
    closed_on date,
    CONSTRAINT new_books_price_cents_check CHECK ((price_cents >= 0))
);
ALTER TABLE public.new_books ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.new_books_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.offline_differences (
    id bigint NOT NULL,
    sale_id bigint NOT NULL,
    kind text NOT NULL,
    product_id bigint,
    paid_cents bigint,
    price_cents bigint,
    on_hand bigint,
    told_units bigint,
    units bigint,
    other_sale_id bigint,
    CONSTRAINT offline_differences_kind_check CHECK ((kind = ANY (ARRAY['price'::text, 'off_sale'::text, 'below_zero'::text, 'shelf_counted'::text, 'drawer_counted'::text, 'not_allowed'::text, 'clock'::text, 'late'::text, 'units'::text, 'sent_twice'::text])))
);
ALTER TABLE public.offline_differences ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.offline_differences_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.offline_passes (
    id bigint NOT NULL,
    token_hash text NOT NULL,
    number text NOT NULL,
    user_id bigint NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    missing_seen bigint DEFAULT 0 NOT NULL
);
ALTER TABLE public.offline_passes ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.offline_passes_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.offline_sales (
    sale_id bigint NOT NULL,
    pass_id bigint NOT NULL,
    place bigint NOT NULL,
    number text NOT NULL,
    told_at bigint NOT NULL,
    recorded_at bigint NOT NULL,
    open boolean DEFAULT false NOT NULL,
    seen_by bigint,
    seen_at bigint,
    CONSTRAINT offline_sales_check CHECK (((seen_by IS NULL) = (seen_at IS NULL))),
    CONSTRAINT offline_sales_check1 CHECK (((NOT open) OR (seen_at IS NULL))),
    CONSTRAINT offline_sales_place_check CHECK ((place > 0))
);
CREATE TABLE public.old_debt_changes (
    id bigint NOT NULL,
    sale_id bigint NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    due_before_cents bigint NOT NULL,
    due_cents bigint NOT NULL
);
ALTER TABLE public.old_debt_changes ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.old_debt_changes_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.old_supplier_debt_changes (
    id bigint NOT NULL,
    purchase_id bigint NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    due_before_cents bigint NOT NULL,
    due_cents bigint NOT NULL
);
ALTER TABLE public.old_supplier_debt_changes ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.old_supplier_debt_changes_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.order_lines (
    id bigint NOT NULL,
    order_id bigint NOT NULL,
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    stock_product_id bigint,
    units bigint DEFAULT 1 NOT NULL,
    CONSTRAINT order_lines_qty_check CHECK ((qty > 0)),
    CONSTRAINT order_lines_units_check CHECK ((units > 0))
);
ALTER TABLE public.order_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.order_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.order_sales (
    order_id bigint NOT NULL,
    sale_id bigint NOT NULL
);
CREATE TABLE public.order_work (
    id bigint NOT NULL,
    order_id bigint NOT NULL,
    stage text NOT NULL,
    person_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    started_at bigint NOT NULL,
    finished_at bigint,
    stopped boolean DEFAULT false NOT NULL,
    photo text,
    note text,
    CONSTRAINT order_work_check CHECK (((stage = 'back'::text) = (person_id IS NULL))),
    CONSTRAINT order_work_check1 CHECK (((stage <> 'back'::text) OR ((note IS NOT NULL) AND (finished_at IS NOT NULL)))),
    CONSTRAINT order_work_stage_check CHECK ((stage = ANY (ARRAY['gather'::text, 'check'::text, 'pack'::text, 'back'::text])))
);
ALTER TABLE public.order_work ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.order_work_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.orders (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    customer_id bigint,
    destination text,
    note text NOT NULL,
    photo text,
    urgent boolean DEFAULT false NOT NULL,
    status text DEFAULT 'ordered'::text NOT NULL,
    sales bigint DEFAULT 0 NOT NULL,
    settled boolean DEFAULT false NOT NULL,
    delivery_id bigint,
    cancelled_reason text,
    cancelled_by bigint,
    closed_on date,
    CONSTRAINT orders_check CHECK (((customer_id IS NOT NULL) OR (destination IS NOT NULL))),
    CONSTRAINT orders_check1 CHECK (((closed_on IS NULL) = ((status <> 'delivered'::text) AND (cancelled_reason IS NULL)))),
    CONSTRAINT orders_check2 CHECK (((cancelled_reason IS NULL) = (cancelled_by IS NULL))),
    CONSTRAINT orders_check3 CHECK (((delivery_id IS NULL) OR ((status = ANY (ARRAY['packed'::text, 'delivered'::text])) AND (cancelled_reason IS NULL)))),
    CONSTRAINT orders_status_check CHECK ((status = ANY (ARRAY['ordered'::text, 'gathered'::text, 'checked'::text, 'packed'::text, 'delivered'::text])))
);
ALTER TABLE public.orders ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.orders_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.owed_goods (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    customer_id bigint NOT NULL,
    sale_id bigint,
    note text NOT NULL,
    photo text,
    receipt_back boolean DEFAULT false NOT NULL,
    delivered_at bigint,
    delivered_by bigint,
    delivered_photo text,
    cancelled_reason text,
    cancelled_by bigint,
    CONSTRAINT owed_goods_check CHECK (((delivered_at IS NULL) = (delivered_by IS NULL))),
    CONSTRAINT owed_goods_check1 CHECK (((cancelled_reason IS NULL) = (cancelled_by IS NULL))),
    CONSTRAINT owed_goods_check2 CHECK (((delivered_at IS NULL) OR (cancelled_reason IS NULL)))
);
ALTER TABLE public.owed_goods ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.owed_goods_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.parked (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    kind text NOT NULL,
    shop_id bigint NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    body text NOT NULL,
    by_agent boolean DEFAULT false NOT NULL,
    CONSTRAINT parked_kind_check CHECK ((kind = ANY (ARRAY['sale'::text, 'purchase'::text])))
);
ALTER TABLE public.parked ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.parked_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE public.payment_methods ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.payment_methods_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.people (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    name text NOT NULL,
    shop_id bigint NOT NULL,
    joined date NOT NULL,
    monthly_pay_cents bigint,
    active boolean DEFAULT true NOT NULL,
    badge_hash text,
    CONSTRAINT people_monthly_pay_cents_check CHECK ((monthly_pay_cents >= 0))
);
ALTER TABLE public.people ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.people_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.photo_files (
    photo_id bigint NOT NULL,
    small bytea NOT NULL,
    whole bytea NOT NULL
);
ALTER TABLE ONLY public.photo_files ALTER COLUMN small SET STORAGE EXTERNAL;
ALTER TABLE ONLY public.photo_files ALTER COLUMN whole SET STORAGE EXTERNAL;
CREATE TABLE public.photo_links (
    id bigint NOT NULL,
    photo_id bigint NOT NULL,
    kind text NOT NULL,
    of_id bigint NOT NULL,
    shop_id bigint,
    business_date date NOT NULL,
    added_at bigint NOT NULL,
    added_by bigint NOT NULL,
    removed_at bigint,
    removed_by bigint,
    CONSTRAINT photo_links_check CHECK (((removed_at IS NULL) = (removed_by IS NULL)))
);
ALTER TABLE public.photo_links ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.photo_links_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.photos (
    id bigint NOT NULL,
    shop_id bigint,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    width bigint NOT NULL,
    height bigint NOT NULL,
    bytes bigint NOT NULL,
    hash text NOT NULL,
    waiting boolean DEFAULT true NOT NULL
);
CREATE SEQUENCE public.product_versions
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;
CREATE TABLE public.price_changes (
    id bigint DEFAULT nextval('public.product_versions'::regclass) NOT NULL,
    product_id bigint NOT NULL,
    level bigint NOT NULL,
    old_cents bigint,
    new_cents bigint,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL
);
CREATE TABLE public.price_copies (
    id bigint NOT NULL,
    name text NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    change text,
    products bigint[] NOT NULL,
    levels bigint[] NOT NULL,
    prices bigint[] NOT NULL,
    packs bigint[] NOT NULL,
    bases bigint[] NOT NULL,
    units bigint[] NOT NULL,
    newest_product bigint NOT NULL,
    CONSTRAINT price_copies_check CHECK ((cardinality(products) = cardinality(prices))),
    CONSTRAINT price_copies_check1 CHECK ((cardinality(levels) = cardinality(prices)))
);
ALTER TABLE public.price_copies ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.price_copies_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.prices (
    product_id bigint NOT NULL,
    level bigint NOT NULL,
    price_cents bigint NOT NULL,
    CONSTRAINT prices_level_check CHECK (((level >= 1) AND (level <= 5))),
    CONSTRAINT prices_price_cents_check CHECK ((price_cents > 0))
);
CREATE TABLE public.products (
    id bigint NOT NULL,
    code text NOT NULL,
    barcode text,
    name text NOT NULL,
    brand text,
    product_group text,
    subgroup text,
    sale_unit text NOT NULL,
    purchase_unit text NOT NULL,
    units_per_purchase_unit bigint DEFAULT 1 NOT NULL,
    active boolean DEFAULT true NOT NULL,
    search_text text NOT NULL,
    base_product_id bigint,
    base_units bigint DEFAULT 1 NOT NULL,
    linked_after_move bigint DEFAULT 0 NOT NULL,
    version bigint DEFAULT 0 NOT NULL,
    photo_url text,
    CONSTRAINT products_base_units_check CHECK (((base_units >= 1) AND (base_units <= 10000))),
    CONSTRAINT products_units_per_purchase_unit_check CHECK ((units_per_purchase_unit > 0))
);
ALTER TABLE public.products ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.products_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.purchase_lines (
    id bigint NOT NULL,
    purchase_id bigint NOT NULL,
    product_id bigint NOT NULL,
    purchase_qty bigint NOT NULL,
    stock_qty bigint NOT NULL,
    unit_price_cents bigint NOT NULL,
    amount_cents bigint NOT NULL,
    freight_cents bigint NOT NULL,
    discount_cents bigint DEFAULT 0 NOT NULL,
    voucher_discount_cents bigint DEFAULT 0 NOT NULL,
    foc boolean DEFAULT false NOT NULL,
    stock_product_id bigint,
    units bigint DEFAULT 1 NOT NULL,
    returned_stock_qty bigint DEFAULT 0 NOT NULL,
    returned_cents bigint DEFAULT 0 NOT NULL,
    first_purchase_id bigint,
    CONSTRAINT purchase_lines_check CHECK (((returned_stock_qty >= 0) AND (returned_stock_qty <= stock_qty))),
    CONSTRAINT purchase_lines_check1 CHECK (((returned_cents >= 0) AND (returned_cents <= amount_cents))),
    CONSTRAINT purchase_lines_discount_cents_check CHECK ((discount_cents >= 0)),
    CONSTRAINT purchase_lines_purchase_qty_check CHECK ((purchase_qty > 0)),
    CONSTRAINT purchase_lines_stock_qty_check CHECK ((stock_qty > 0)),
    CONSTRAINT purchase_lines_units_check CHECK ((units > 0)),
    CONSTRAINT purchase_lines_voucher_discount_cents_check CHECK ((voucher_discount_cents >= 0))
);
ALTER TABLE public.purchase_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.purchase_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.purchase_return_lines (
    id bigint NOT NULL,
    return_id bigint NOT NULL,
    purchase_line_id bigint,
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    in_sale_units boolean NOT NULL,
    stock_qty bigint NOT NULL,
    unit_price_cents bigint,
    amount_cents bigint NOT NULL,
    cost_cents bigint DEFAULT 0 NOT NULL,
    right_cost_cents bigint DEFAULT 0 NOT NULL,
    stock_product_id bigint,
    units bigint DEFAULT 1 NOT NULL,
    CONSTRAINT purchase_return_lines_amount_cents_check CHECK ((amount_cents >= 0)),
    CONSTRAINT purchase_return_lines_qty_check CHECK ((qty > 0)),
    CONSTRAINT purchase_return_lines_stock_qty_check CHECK ((stock_qty > 0)),
    CONSTRAINT purchase_return_lines_units_check CHECK ((units > 0))
);
ALTER TABLE public.purchase_return_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.purchase_return_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.purchase_returns (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    supplier_id bigint NOT NULL,
    purchase_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    total_cents bigint NOT NULL,
    received_cents bigint DEFAULT 0 NOT NULL,
    credited_cents bigint DEFAULT 0 NOT NULL,
    remark text,
    voided boolean DEFAULT false NOT NULL,
    voided_on date,
    CONSTRAINT purchase_returns_check CHECK (((received_cents + credited_cents) <= total_cents)),
    CONSTRAINT purchase_returns_check1 CHECK ((voided = (voided_on IS NOT NULL))),
    CONSTRAINT purchase_returns_check2 CHECK (((NOT voided) OR ((received_cents + credited_cents) = 0))),
    CONSTRAINT purchase_returns_credited_cents_check CHECK ((credited_cents >= 0)),
    CONSTRAINT purchase_returns_received_cents_check CHECK ((received_cents >= 0)),
    CONSTRAINT purchase_returns_total_cents_check CHECK ((total_cents >= 0))
);
ALTER TABLE public.purchase_returns ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.purchase_returns_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE public.purchases ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.purchases_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.receipt_shares (
    receipt_id bigint NOT NULL,
    sale_id bigint NOT NULL,
    amount_cents bigint NOT NULL,
    CONSTRAINT receipt_shares_amount_cents_check CHECK ((amount_cents > 0))
);
CREATE VIEW public.receipt_parts AS
 SELECT receipts.id AS receipt_id,
    receipts.sale_id,
    receipts.amount_cents
   FROM public.receipts
  WHERE (receipts.sale_id IS NOT NULL)
UNION ALL
 SELECT receipt_shares.receipt_id,
    receipt_shares.sale_id,
    receipt_shares.amount_cents
   FROM public.receipt_shares;
ALTER TABLE public.receipts ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.receipts_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.requests (
    key text NOT NULL,
    fingerprint text NOT NULL,
    response text NOT NULL,
    created_at bigint NOT NULL
);
CREATE TABLE public.right_costs (
    sale_line_id bigint NOT NULL,
    cost_cents bigint NOT NULL
);
CREATE TABLE public.said_sellers (
    product_id bigint NOT NULL,
    supplier_id bigint NOT NULL,
    no_until bigint
);
CREATE TABLE public.sale_credits (
    return_id bigint NOT NULL,
    sale_id bigint NOT NULL,
    amount_cents bigint NOT NULL,
    CONSTRAINT sale_credits_amount_cents_check CHECK ((amount_cents > 0))
);
CREATE TABLE public.sale_lines (
    id bigint NOT NULL,
    sale_id bigint NOT NULL,
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    list_price_cents bigint,
    unit_price_cents bigint NOT NULL,
    amount_cents bigint NOT NULL,
    cost_cents bigint NOT NULL,
    returned_qty bigint DEFAULT 0 NOT NULL,
    price_level bigint,
    discount_cents bigint DEFAULT 0 NOT NULL,
    voucher_discount_cents bigint DEFAULT 0 NOT NULL,
    foc boolean DEFAULT false NOT NULL,
    stock_product_id bigint,
    units bigint DEFAULT 1 NOT NULL,
    CONSTRAINT sale_lines_check CHECK (((returned_qty >= 0) AND (returned_qty <= qty))),
    CONSTRAINT sale_lines_discount_cents_check CHECK ((discount_cents >= 0)),
    CONSTRAINT sale_lines_price_level_check CHECK (((price_level >= 1) AND (price_level <= 5))),
    CONSTRAINT sale_lines_qty_check CHECK ((qty > 0)),
    CONSTRAINT sale_lines_units_check CHECK ((units > 0)),
    CONSTRAINT sale_lines_voucher_discount_cents_check CHECK ((voucher_discount_cents >= 0))
);
ALTER TABLE public.sale_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.sale_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.sale_return_lines (
    id bigint NOT NULL,
    return_id bigint NOT NULL,
    sale_line_id bigint,
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    amount_cents bigint NOT NULL,
    cost_cents bigint NOT NULL,
    stock_product_id bigint,
    units bigint DEFAULT 1 NOT NULL,
    broken boolean DEFAULT false NOT NULL,
    broken_left bigint DEFAULT 0 NOT NULL,
    CONSTRAINT sale_return_lines_broken_left_check CHECK ((broken_left >= 0)),
    CONSTRAINT sale_return_lines_qty_check CHECK ((qty > 0)),
    CONSTRAINT sale_return_lines_units_check CHECK ((units > 0))
);
ALTER TABLE public.sale_return_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.sale_return_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE public.sale_returns ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.sale_returns_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.sale_steps (
    id bigint NOT NULL,
    sale_id bigint NOT NULL,
    step text NOT NULL,
    marked_at bigint NOT NULL,
    marked_by bigint NOT NULL,
    taken_back_at bigint,
    taken_back_by bigint,
    CONSTRAINT sale_steps_check CHECK (((taken_back_at IS NULL) = (taken_back_by IS NULL))),
    CONSTRAINT sale_steps_step_check CHECK ((step = ANY (ARRAY['at_gate'::text, 'accepted'::text, 'arrived'::text])))
);
ALTER TABLE public.sale_steps ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.sale_steps_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.sales (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    customer_id bigint,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    total_cents bigint NOT NULL,
    returned_cents bigint DEFAULT 0 NOT NULL,
    paid_cents bigint DEFAULT 0 NOT NULL,
    credited_cents bigint DEFAULT 0 NOT NULL,
    discount_cents bigint DEFAULT 0 NOT NULL,
    remark text,
    old_debt boolean DEFAULT false NOT NULL,
    CONSTRAINT sales_check CHECK (((NOT old_debt) OR (customer_id IS NOT NULL))),
    CONSTRAINT sales_check1 CHECK (((returned_cents >= 0) AND (returned_cents <= total_cents))),
    CONSTRAINT sales_check2 CHECK (((paid_cents + credited_cents) <= total_cents)),
    CONSTRAINT sales_credited_cents_check CHECK ((credited_cents >= 0)),
    CONSTRAINT sales_discount_cents_check CHECK ((discount_cents >= 0)),
    CONSTRAINT sales_paid_cents_check CHECK ((paid_cents >= 0))
);
ALTER TABLE public.sales ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.sales_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.schema_version (
    version bigint NOT NULL
);
CREATE TABLE public.sessions (
    token_hash text NOT NULL,
    user_id bigint NOT NULL,
    shop_id bigint,
    expires_at bigint NOT NULL
);
CREATE TABLE public.shops (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    code text NOT NULL,
    name text NOT NULL,
    history_days bigint DEFAULT 1 NOT NULL,
    default_price_level bigint DEFAULT 1 NOT NULL,
    scan_asks_qty boolean DEFAULT true NOT NULL,
    sell_without_stock boolean DEFAULT true NOT NULL,
    takes_all_payments boolean DEFAULT false NOT NULL,
    uses_customer_prices boolean DEFAULT false NOT NULL,
    cash_difference_cents bigint DEFAULT 0 NOT NULL,
    opening_cash_cents bigint DEFAULT 0 NOT NULL,
    sells_offline boolean DEFAULT false NOT NULL,
    returns_without_voucher boolean DEFAULT false NOT NULL,
    slip_name text DEFAULT ''::text NOT NULL,
    slip_address text DEFAULT ''::text NOT NULL,
    slip_phones text DEFAULT ''::text NOT NULL,
    slip_footer text DEFAULT ''::text NOT NULL,
    CONSTRAINT shops_cash_difference_cents_check CHECK ((cash_difference_cents >= 0)),
    CONSTRAINT shops_default_price_level_check CHECK (((default_price_level >= 1) AND (default_price_level <= 5))),
    CONSTRAINT shops_history_days_check CHECK (((history_days >= 1) AND (history_days <= 366))),
    CONSTRAINT shops_opening_cash_cents_check CHECK ((opening_cash_cents >= 0))
);
ALTER TABLE public.shops ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.shops_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.short_names (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    short text NOT NULL,
    means text NOT NULL,
    active boolean DEFAULT true NOT NULL
);
ALTER TABLE public.short_names ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.short_names_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE VIEW public.sold_by AS
 SELECT COALESCE(p.base_product_id, p.id) AS holder_id,
    b.supplier_id
   FROM ((( SELECT l.product_id,
            v.supplier_id,
            max(COALESCE(l.first_purchase_id, v.id)) AS newest
           FROM (public.purchases v
             JOIN public.purchase_lines l ON ((l.purchase_id = v.id)))
          WHERE (NOT v.voided)
          GROUP BY l.product_id, v.supplier_id) b
     JOIN public.products p ON ((p.id = b.product_id)))
     LEFT JOIN public.said_sellers s ON (((s.product_id = b.product_id) AND (s.supplier_id = b.supplier_id))))
  WHERE ((s.no_until IS NULL) OR (b.newest > s.no_until))
UNION
 SELECT COALESCE(p.base_product_id, p.id) AS holder_id,
    s.supplier_id
   FROM (public.said_sellers s
     JOIN public.products p ON ((p.id = s.product_id)))
  WHERE (s.no_until IS NULL);
CREATE SEQUENCE public.stock_changes
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;
CREATE TABLE public.stock (
    shop_id bigint NOT NULL,
    product_id bigint NOT NULL,
    qty bigint NOT NULL,
    value_cents bigint NOT NULL,
    layers bigint[] DEFAULT '{}'::bigint[] NOT NULL,
    last_move bigint DEFAULT nextval('public.stock_changes'::regclass) NOT NULL,
    below_zero boolean GENERATED ALWAYS AS ((qty < 0)) STORED NOT NULL,
    CONSTRAINT stock_check CHECK (((qty > 0) = (cardinality(layers) > 0))),
    CONSTRAINT stock_check1 CHECK (
CASE
    WHEN (qty > 0) THEN (value_cents >= 0)
    WHEN (qty = 0) THEN (value_cents = 0)
    ELSE (value_cents <= 0)
END)
)
WITH (fillfactor='50');
CREATE TABLE public.stock_adjustments (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    product_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    reason text NOT NULL,
    qty_change bigint NOT NULL,
    unit_cost_cents bigint,
    note text DEFAULT ''::text NOT NULL,
    CONSTRAINT stock_adjustments_reason_check CHECK ((reason = ANY (ARRAY['opening'::text, 'count'::text])))
);
ALTER TABLE public.stock_adjustments ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.stock_adjustments_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.stock_check_lines (
    id bigint NOT NULL,
    check_id bigint NOT NULL,
    shop_id bigint NOT NULL,
    product_id bigint NOT NULL,
    counted_qty bigint NOT NULL,
    expected_qty bigint NOT NULL,
    last_move_id bigint NOT NULL,
    earlier_difference_qty bigint,
    status text NOT NULL,
    answered_by bigint,
    answered_at bigint,
    answer text,
    CONSTRAINT stock_check_lines_check CHECK (((status <> 'same'::text) OR ((counted_qty = expected_qty) AND (earlier_difference_qty IS NULL)))),
    CONSTRAINT stock_check_lines_check1 CHECK (((status <> 'corrected'::text) OR (counted_qty <> expected_qty))),
    CONSTRAINT stock_check_lines_check2 CHECK (((status = ANY (ARRAY['corrected'::text, 'accepted'::text])) = (answered_by IS NOT NULL))),
    CONSTRAINT stock_check_lines_check3 CHECK (((answered_by IS NULL) = (answered_at IS NULL))),
    CONSTRAINT stock_check_lines_counted_qty_check CHECK ((counted_qty >= 0)),
    CONSTRAINT stock_check_lines_status_check CHECK ((status = ANY (ARRAY['same'::text, 'open'::text, 'corrected'::text, 'accepted'::text, 'overtaken'::text])))
);
ALTER TABLE public.stock_check_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.stock_check_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.stock_check_people (
    check_id bigint NOT NULL,
    person_id bigint NOT NULL
);
CREATE TABLE public.stock_checks (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    business_date date NOT NULL,
    created_at bigint NOT NULL,
    user_id bigint NOT NULL,
    note text NOT NULL,
    photo text
);
ALTER TABLE public.stock_checks ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.stock_checks_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.stock_moves (
    id bigint NOT NULL,
    shop_id bigint NOT NULL,
    product_id bigint NOT NULL,
    business_date date NOT NULL,
    kind text NOT NULL,
    ref_id bigint,
    line_id bigint,
    qty bigint NOT NULL,
    value_cents bigint NOT NULL,
    user_id bigint NOT NULL,
    guessed boolean DEFAULT false NOT NULL,
    created_at bigint NOT NULL,
    adjustment_id bigint,
    CONSTRAINT stock_moves_kind_check CHECK ((kind = ANY (ARRAY['sale'::text, 'return'::text, 'purchase'::text, 'opening'::text, 'count'::text, 'void'::text, 'transfer'::text, 'correction'::text, 'transfer_correction'::text, 'purchase_return'::text])))
);
ALTER TABLE public.stock_moves ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.stock_moves_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.supplier_credits (
    return_id bigint NOT NULL,
    purchase_id bigint NOT NULL,
    amount_cents bigint NOT NULL,
    CONSTRAINT supplier_credits_amount_cents_check CHECK ((amount_cents > 0))
);
ALTER TABLE public.supplier_payments ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.supplier_payments_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
ALTER TABLE public.supplier_refunds ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.supplier_refunds_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.suppliers (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    name text NOT NULL,
    phone text NOT NULL,
    address text DEFAULT ''::text NOT NULL,
    search_text text NOT NULL,
    bank_account text,
    credit_limit_cents bigint,
    credit_days bigint,
    CONSTRAINT suppliers_credit_days_check CHECK ((credit_days >= 0)),
    CONSTRAINT suppliers_credit_limit_cents_check CHECK ((credit_limit_cents >= 0))
);
ALTER TABLE public.suppliers ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.suppliers_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.transfer_events (
    id bigint NOT NULL,
    transfer_id bigint NOT NULL,
    product_id bigint NOT NULL,
    kind text NOT NULL,
    qty bigint NOT NULL,
    note text DEFAULT ''::text NOT NULL,
    user_id bigint NOT NULL,
    created_at bigint NOT NULL,
    CONSTRAINT transfer_events_kind_check CHECK ((kind = ANY (ARRAY['counted'::text, 'back_to_sender'::text, 'lost_by_sender'::text, 'lost_by_receiver'::text, 'also_sent'::text, 'found'::text, 'miscounted'::text, 'corrected'::text]))),
    CONSTRAINT transfer_events_qty_check CHECK ((qty >= 0))
);
ALTER TABLE public.transfer_events ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.transfer_events_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.transfer_lines (
    id bigint NOT NULL,
    transfer_id bigint NOT NULL,
    product_id bigint NOT NULL,
    requested_qty bigint,
    qty bigint NOT NULL,
    left_qty bigint NOT NULL,
    left_cents bigint NOT NULL,
    left_layers bigint[] DEFAULT '{}'::bigint[] NOT NULL,
    counted_qty bigint,
    received_qty bigint DEFAULT 0 NOT NULL,
    ignored_qty bigint DEFAULT 0 NOT NULL,
    CONSTRAINT transfer_lines_check CHECK (((left_qty > 0) OR (left_cents = 0))),
    CONSTRAINT transfer_lines_counted_qty_check CHECK ((counted_qty >= 0)),
    CONSTRAINT transfer_lines_ignored_qty_check CHECK ((ignored_qty >= 0)),
    CONSTRAINT transfer_lines_left_cents_check CHECK ((left_cents >= 0)),
    CONSTRAINT transfer_lines_left_qty_check CHECK ((left_qty >= 0)),
    CONSTRAINT transfer_lines_qty_check CHECK ((qty >= 0)),
    CONSTRAINT transfer_lines_received_qty_check CHECK ((received_qty >= 0))
);
ALTER TABLE public.transfer_lines ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.transfer_lines_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.transfers (
    id bigint NOT NULL,
    number text NOT NULL,
    shop_id bigint NOT NULL,
    to_shop_id bigint NOT NULL,
    user_id bigint NOT NULL,
    business_date date NOT NULL,
    last_date date NOT NULL,
    CONSTRAINT transfers_check CHECK ((shop_id <> to_shop_id))
);
ALTER TABLE public.transfers ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.transfers_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.user_shops (
    user_id bigint NOT NULL,
    shop_id bigint NOT NULL
);
CREATE TABLE public.users (
    id bigint NOT NULL,
    version bigint DEFAULT 1 NOT NULL,
    username text NOT NULL,
    password_hash text NOT NULL,
    role text NOT NULL,
    can_change_prices boolean DEFAULT false NOT NULL,
    can_change_many_prices boolean DEFAULT false NOT NULL,
    can_type_prices boolean DEFAULT false NOT NULL,
    can_take_old_returns boolean DEFAULT false NOT NULL,
    active boolean DEFAULT true NOT NULL,
    can_discount boolean DEFAULT true NOT NULL,
    can_sell boolean DEFAULT true NOT NULL,
    can_purchase boolean DEFAULT true NOT NULL,
    can_correct_purchases boolean DEFAULT true NOT NULL,
    can_take_returns boolean DEFAULT true NOT NULL,
    can_transfer boolean DEFAULT true NOT NULL,
    can_enter_expenses boolean DEFAULT true NOT NULL,
    can_collect_debts boolean DEFAULT true NOT NULL,
    can_add_customers boolean DEFAULT true NOT NULL,
    can_see_all_vouchers boolean DEFAULT false NOT NULL,
    can_see_costs boolean DEFAULT false NOT NULL,
    can_see_other_shops_stock boolean DEFAULT false NOT NULL,
    can_see_ledger boolean DEFAULT false NOT NULL,
    can_change_slip boolean DEFAULT false NOT NULL,
    can_see_totals boolean DEFAULT false NOT NULL,
    can_see_profit boolean DEFAULT false NOT NULL,
    can_check_broken boolean DEFAULT false NOT NULL,
    can_pay_suppliers boolean DEFAULT false NOT NULL,
    can_fix_recent_vouchers boolean DEFAULT false NOT NULL,
    can_close_day boolean DEFAULT true NOT NULL,
    can_move_cash boolean DEFAULT false NOT NULL,
    can_manage_people boolean DEFAULT false NOT NULL,
    can_record_attendance boolean DEFAULT true NOT NULL,
    can_receive_goods boolean DEFAULT true NOT NULL,
    can_handle_orders boolean DEFAULT true NOT NULL,
    can_check_stock boolean DEFAULT true NOT NULL,
    can_check_bank boolean DEFAULT false NOT NULL,
    CONSTRAINT users_role_check CHECK ((role = ANY (ARRAY['owner'::text, 'staff'::text])))
);
ALTER TABLE public.users ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.users_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.voids (
    id bigint NOT NULL,
    kind text NOT NULL,
    ref_id bigint NOT NULL,
    user_id bigint NOT NULL,
    reason text NOT NULL,
    created_at bigint NOT NULL,
    CONSTRAINT voids_kind_check CHECK ((kind = ANY (ARRAY['purchase'::text, 'expense'::text, 'receipt'::text, 'supplier_payment'::text, 'cash_move'::text, 'purchase_return'::text, 'supplier_refund'::text])))
);
ALTER TABLE public.voids ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (
    SEQUENCE NAME public.voids_id_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
CREATE TABLE public.work_hours (
    shop_id bigint NOT NULL,
    start_minute bigint NOT NULL,
    end_minute bigint NOT NULL,
    CONSTRAINT work_hours_check CHECK ((start_minute < end_minute)),
    CONSTRAINT work_hours_end_minute_check CHECK ((end_minute < 1440)),
    CONSTRAINT work_hours_start_minute_check CHECK ((start_minute >= 0))
);
INSERT INTO public.activity VALUES (1, 1798286312, 1, NULL, 'sign_in', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (2, 1798286312, 1, 1, 'shop', 1, 'Shop A', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (3, 1798286312, 1, 2, 'shop', 2, 'Shop B', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (4, 1798286312, 1, 3, 'shop', 3, 'Shop C', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (5, 1798286312, 1, NULL, 'product', 1, 'PEN Pen', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (6, 1798286312, 1, NULL, 'product', 2, 'CUP Cup', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (7, 1798286312, 1, NULL, 'product', 3, 'PENBOX Pens', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (8, 1798286312, 1, NULL, 'product', 4, 'CUPBOX Cups', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (9, 1798286312, 1, NULL, 'product_link', 3, 'PENBOX Pens', 'PEN Pen', NULL, '{"units":10}', NULL);
INSERT INTO public.activity VALUES (10, 1798286312, 1, NULL, 'customer', 1, 'Someone', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (11, 1798286312, 1, NULL, 'supplier', 1, 'Someone', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (12, 1798286312, 1, NULL, 'supplier', 2, 'Another', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (13, 1798286312, 1, NULL, 'payment_method', 2, 'Bank', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (14, 1798286312, 1, NULL, 'account', 2, 'clerk', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (15, 1798286312, 1, 1, 'sign_in', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (16, 1798286312, 1, 2, 'sign_in', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (17, 1798286312, 1, 3, 'sign_in', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (18, 1798286312, 2, 2, 'sign_in', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (19, 1798286312, 1, 1, 'stock_correction', 1, 'PEN Pen', NULL, NULL, '{"goods":[{"product":"PEN Pen","qty_change":7}],"reason":"opening"}', NULL);
INSERT INTO public.activity VALUES (20, 1798286312, 1, 3, 'stock_correction', 1, 'PEN Pen', NULL, NULL, '{"goods":[{"product":"PEN Pen","qty_change":3}],"reason":"opening"}', NULL);
INSERT INTO public.activity VALUES (21, 1798286312, 1, 2, 'purchase', 1, 'B-P-000001', 'Someone', 4296, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (22, 1798286312, 1, 2, 'purchase', 2, 'B-P-000002', 'Someone', 2638, '{"due_cents":2638,"lines":2}', NULL);
INSERT INTO public.activity VALUES (23, 1798286312, 1, 2, 'supplier_payment', NULL, 'B-SP-000002', 'Someone', 500, '{"purchase":"B-P-000002"}', NULL);
INSERT INTO public.activity VALUES (24, 1798286312, 1, 2, 'purchase_return', 1, 'B-PR-000001', 'Someone', 320, '{"lines":1,"received_cents":100}', NULL);
INSERT INTO public.activity VALUES (25, 1798286312, 1, 2, 'purchase_return', 2, 'B-PR-000002', 'Another', 320, '{"lines":1,"received_cents":100}', NULL);
INSERT INTO public.activity VALUES (26, 1798286312, 1, 2, 'sale', 1, 'B-S-000001', 'Someone', 5000, '{"due_cents":4000,"lines":2}', NULL);
INSERT INTO public.activity VALUES (27, 1798286312, 1, 2, 'sale', 2, 'B-S-000002', 'Someone', 5000, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (28, 1798286312, 1, 2, 'sale_step', 1, 'B-S-000001', NULL, NULL, '{"step":"arrived"}', NULL);
INSERT INTO public.activity VALUES (29, 1798286312, 1, 2, 'receipt', NULL, 'B-R-000003', 'Someone', 700, '{"sales":["B-S-000001"]}', NULL);
INSERT INTO public.activity VALUES (30, 1798286312, 1, 2, 'customer', 2, 'Other customer', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (31, 1798286312, 1, 2, 'purchase', 3, 'B-P-000003', 'Someone', 633, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (32, 1798286312, 1, 2, 'sale', 3, 'B-S-000003', 'Other customer', 1000, '{"due_cents":1000,"lines":1}', NULL);
INSERT INTO public.activity VALUES (33, 1798286312, 1, 2, 'sale', 4, 'B-S-000004', 'Other customer', 2000, '{"due_cents":2000,"lines":1}', NULL);
INSERT INTO public.activity VALUES (34, 1798286312, 1, 2, 'receipt', 4, 'B-R-000004', 'Other customer', 1500, '{"sales":["B-S-000003","B-S-000004"]}', NULL);
INSERT INTO public.activity VALUES (35, 1798286312, 1, 2, 'return', 1, 'B-RT-000001', 'Someone', 1000, '{"broken":1,"lines":1,"refund_cents":0}', NULL);
INSERT INTO public.activity VALUES (36, 1798286312, 1, 2, 'transfer', 1, 'B-T-000001', 'Shop A', NULL, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (37, 1798286312, 1, 2, 'transfer', 2, 'B-T-000002', 'Shop A', NULL, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (38, 1798286312, 1, 1, 'transfer_count', 2, 'B-T-000002', 'Shop B', NULL, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (39, 1798286312, 1, 2, 'expense', 1, 'B-E-000001', NULL, 90, '{"category":"Rent"}', NULL);
INSERT INTO public.activity VALUES (40, 1798286312, 1, 2, 'cash_move', 1, 'B-C-000001', 'Shop A', 50, '{"direction":"out"}', NULL);
INSERT INTO public.activity VALUES (41, 1798286312, 1, 2, 'parked', 1, NULL, NULL, NULL, '{"of":"sale"}', NULL);
INSERT INTO public.activity VALUES (42, 1798286312, 1, 2, 'parked', 2, NULL, NULL, NULL, '{"of":"purchase"}', NULL);
INSERT INTO public.activity VALUES (43, 1798286312, 1, 2, 'cash_count', NULL, NULL, NULL, 1, '{"date":"2026-12-26","expected_cents":2117}', NULL);
INSERT INTO public.activity VALUES (44, 1798286312, 1, 2, 'working_hours', 2, NULL, NULL, NULL, '{"end":"23:59","start":"00:00"}', NULL);
INSERT INTO public.activity VALUES (45, 1798286312, 1, 2, 'person', 1, 'At work', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (46, 1798286312, 1, 2, 'person', 2, 'At home', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (47, 1798286312, 1, 2, 'attendance', 1, 'At work', NULL, NULL, '{"status":"came"}', NULL);
INSERT INTO public.activity VALUES (48, 1798286312, 1, 2, 'attendance', 1, 'At work', NULL, NULL, '{"status":"asked"}', NULL);
INSERT INTO public.activity VALUES (49, 1798286312, 1, 2, 'badge', 2, 'At home', NULL, NULL, '{"own_card":true}', NULL);
INSERT INTO public.activity VALUES (50, 1798286312, 1, 2, 'late_scan', 1, 'At home', NULL, NULL, '{"scanned_at":1798286252}', NULL);
INSERT INTO public.activity VALUES (51, 1798286312, 1, 2, 'arrival', 1, NULL, 'Someone', NULL, NULL, NULL);
INSERT INTO public.activity VALUES (52, 1798286312, 1, 2, 'arrival_entered', 1, 'B-P-000001', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (53, 1798286312, 1, 2, 'arrival', 2, NULL, 'Someone', NULL, NULL, NULL);
INSERT INTO public.activity VALUES (54, 1798286312, 1, 2, 'owed', 1, NULL, 'Someone', NULL, '{"note":"Chairs"}', NULL);
INSERT INTO public.activity VALUES (55, 1798286312, 1, 1, 'bank_account', 1, 'Account', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (56, 1798286312, 1, 1, 'bank_statement', 1, 'Account', NULL, NULL, '{"found":1,"new":3}', NULL);
INSERT INTO public.activity VALUES (57, 1798286312, 1, 2, 'receipt', 5, 'B-R-000005', 'Other customer', 41, '{"sales":["B-S-000004"]}', NULL);
INSERT INTO public.activity VALUES (58, 1798286312, 1, 2, 'order', 1, NULL, 'Someone', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (59, 1798286312, 1, 2, 'order', 2, NULL, 'Someone', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (60, 1798286312, 1, 2, 'order_start', 2, NULL, 'At work', NULL, '{"stage":"gather"}', NULL);
INSERT INTO public.activity VALUES (61, 1798286312, 1, 2, 'order_finish', 2, NULL, 'At work', NULL, '{"status":"gathered"}', NULL);
INSERT INTO public.activity VALUES (62, 1798286312, 1, 2, 'order_start', 2, NULL, 'At work', NULL, '{"stage":"check"}', NULL);
INSERT INTO public.activity VALUES (63, 1798286312, 1, 2, 'order_finish', 2, NULL, 'At work', NULL, '{"status":"checked"}', NULL);
INSERT INTO public.activity VALUES (64, 1798286312, 1, 2, 'order_start', 2, NULL, 'At work', NULL, '{"stage":"pack"}', NULL);
INSERT INTO public.activity VALUES (65, 1798286312, 1, 2, 'order_finish', 2, NULL, 'At work', NULL, '{"status":"packed"}', NULL);
INSERT INTO public.activity VALUES (66, 1798286312, 1, 2, 'order', 3, NULL, 'Someone', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (67, 1798286312, 1, 2, 'order_start', 3, NULL, 'At work', NULL, '{"stage":"gather"}', NULL);
INSERT INTO public.activity VALUES (68, 1798286312, 1, 2, 'order_finish', 3, NULL, 'At work', NULL, '{"status":"gathered"}', NULL);
INSERT INTO public.activity VALUES (69, 1798286312, 1, 2, 'order_start', 3, NULL, 'At work', NULL, '{"stage":"check"}', NULL);
INSERT INTO public.activity VALUES (70, 1798286312, 1, 2, 'order_finish', 3, NULL, 'At work', NULL, '{"status":"checked"}', NULL);
INSERT INTO public.activity VALUES (71, 1798286312, 1, 2, 'order_start', 3, NULL, 'At work', NULL, '{"stage":"pack"}', NULL);
INSERT INTO public.activity VALUES (72, 1798286312, 1, 2, 'order_finish', 3, NULL, 'At work', NULL, '{"status":"packed"}', NULL);
INSERT INTO public.activity VALUES (73, 1798286312, 1, 2, 'order', 4, NULL, 'Someone', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (74, 1798286312, 1, 2, 'order_start', 4, NULL, 'At work', NULL, '{"stage":"gather"}', NULL);
INSERT INTO public.activity VALUES (75, 1798286312, 1, 2, 'delivery', 1, NULL, 'At work', NULL, '{"orders":1}', NULL);
INSERT INTO public.activity VALUES (76, 1798286312, 1, 2, 'customer_group', 1, 'Schools', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (77, 1798286312, 1, 2, 'customer_group_members', 1, 'Schools', NULL, NULL, '{"added":1,"removed":0}', NULL);
INSERT INTO public.activity VALUES (78, 1798286312, 1, 2, 'new_book', 1, 'Grade 5', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (79, 1798286312, 1, 2, 'new_book', 2, 'Grade 8', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (80, 1798286312, 1, 2, 'new_book_customers', 1, 'Grade 5', NULL, NULL, '{"added":2}', NULL);
INSERT INTO public.activity VALUES (81, 1798286312, 1, 2, 'new_book_answer', 1, 'Grade 5', 'Someone', NULL, '{"answer":"order","qty":2}', NULL);
INSERT INTO public.activity VALUES (82, 1798286312, 1, 2, 'stock_check', 1, NULL, NULL, NULL, '{"differs":1,"products":1}', NULL);
INSERT INTO public.activity VALUES (83, 1798286312, 2, 2, 'offline_pass', NULL, 'B-T1', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (84, 1798286312, 1, 3, 'offline_pass', NULL, 'C-T2', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (85, 1798286312, 1, 3, 'sale', 5, 'C-S-000001', NULL, 700, '{"discount_cents":300,"lines":1,"sold_at":1798286312}', '{big_discount,below_zero}');
INSERT INTO public.activity VALUES (86, 1798286312, 1, 2, 'old_debt', NULL, NULL, NULL, 1000, '{"vouchers":["OLD A-1"]}', NULL);
INSERT INTO public.activity VALUES (87, 1798286312, 1, 2, 'old_supplier_debt', NULL, NULL, NULL, 1000, '{"vouchers":["OLD A-1"]}', NULL);
INSERT INTO public.activity VALUES (88, 1798286312, 1, 1, 'price_change', 2, 'CUP Cup', NULL, NULL, '{"prices":[{"level":5,"new_cents":700,"old_cents":null,"product":"CUP Cup"}]}', '{price_changed}');
INSERT INTO public.activity VALUES (89, 1798286312, 1, 1, 'price_copy', 1, 'Before', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (90, 1798286312, 1, 1, 'price_change', 2, 'CUP Cup', NULL, NULL, '{"prices":[{"level":5,"new_cents":800,"old_cents":700,"product":"CUP Cup"}]}', '{price_changed}');
INSERT INTO public.activity VALUES (91, 1798286313, 1, 2, 'purchase_return', 3, 'B-PR-000003', 'Someone', 422, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (92, 1798286313, 1, 2, 'purchase_return', 4, 'B-PR-000004', 'Someone', 400, '{"lines":1,"received_cents":200}', NULL);
INSERT INTO public.activity VALUES (93, 1798286313, 1, 2, 'parked_change', 1, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (94, 1798286313, 1, 1, 'price_change', NULL, NULL, NULL, NULL, '{"many":{"changed_prices":4,"changed_products":2,"levels":[1,2],"percent_hundredths":1000}}', '{price_changed}');
INSERT INTO public.activity VALUES (95, 1798286313, 1, 1, 'seller', 1, 'Someone', NULL, NULL, '{"products":1,"sells":false}', NULL);
INSERT INTO public.activity VALUES (96, 1798286313, 1, 2, 'seller', 2, 'Another', NULL, NULL, '{"products":2,"sells":true}', NULL);
INSERT INTO public.activity VALUES (97, 1798286313, 2, 2, 'sale', 7, 'B-S-000005', NULL, 12000, '{"discount_cents":1200,"lines":1,"sold_at":1798286313}', '{below_zero}');
INSERT INTO public.activity VALUES (99, 1798286313, 1, 3, 'sale', 9, 'C-S-000002', NULL, 5000, '{"discount_cents":500,"lines":1,"sold_at":1798286313}', '{below_zero}');
INSERT INTO public.activity VALUES (100, 1798286313, 1, 3, 'offline_seen', 5, 'C-S-000001', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (101, 1798286313, 2, 2, 'sale', 10, 'B-S-000006', NULL, 1000, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (102, 1798286313, 1, 2, 'return', 2, 'B-RT-000002', 'Someone', 4000, '{"lines":1,"refund_cents":700}', NULL);
INSERT INTO public.activity VALUES (103, 1798286313, 1, 2, 'return', 3, 'B-RT-000003', 'Someone', 2000, '{"lines":1,"refund_cents":2000}', NULL);
INSERT INTO public.activity VALUES (104, 1798286313, 1, 2, 'old_debt', NULL, NULL, NULL, 1200, '{"vouchers":["OLD A-2","OLD A-3"]}', NULL);
INSERT INTO public.activity VALUES (105, 1798286313, 1, 2, 'old_supplier_debt', NULL, NULL, NULL, 1200, '{"vouchers":["OLD A-2","OLD A-3"]}', NULL);
INSERT INTO public.activity VALUES (106, 1798286313, 1, 2, 'return', 4, 'B-RT-000004', 'Someone', 900, '{"lines":1,"refund_cents":400,"without_voucher":true}', '{without_voucher}');
INSERT INTO public.activity VALUES (107, 1798286313, 1, 2, 'void', 4, 'B-R-000004', NULL, 1500, '{"date":"2026-12-26","entered_by":"owner","of":"receipt","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (108, 1798286313, 1, 2, 'void', 3, 'B-R-000003', NULL, 700, '{"date":"2026-12-26","entered_by":"owner","of":"receipt","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (109, 1798286313, 1, 2, 'purchase', 7, 'B-P-000004', 'Someone', 3548, '{"lines":2,"prices":[{"level":2,"new_cents":950,"old_cents":1000,"product":"PEN Pen"}]}', '{price_changed}');
INSERT INTO public.activity VALUES (110, 1798286313, 1, 2, 'purchase', 8, 'B-P-000005', 'Someone', 1000, '{"due_cents":1000,"lines":1}', NULL);
INSERT INTO public.activity VALUES (111, 1798286313, 1, 2, 'void', 2, 'B-P-000002', 'Someone', 2638, '{"date":"2026-12-26","entered_by":"owner","of":"purchase","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (112, 1798286313, 1, 2, 'void', 1, 'B-SR-000001', 'Someone', 100, '{"date":"2026-12-26","entered_by":"owner","of":"supplier_refund","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (113, 1798286313, 1, 2, 'void', 1, 'B-PR-000001', 'Someone', 320, '{"date":"2026-12-26","entered_by":"owner","of":"purchase_return","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (114, 1798286313, 1, 1, 'transfer', 3, 'A-T-000001', 'Shop B', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (115, 1798286313, 1, 1, 'transfer_count', 1, 'B-T-000001', 'Shop B', NULL, '{"lines":2}', NULL);
INSERT INTO public.activity VALUES (116, 1798286313, 1, 2, 'transfer_correction', 2, 'B-T-000002', 'Shop A', NULL, '{"lines":1}', NULL);
INSERT INTO public.activity VALUES (117, 1798286313, 1, 1, 'broken', 1, 'PEN Pen', NULL, NULL, '{"outcome":"good","qty":1}', NULL);
INSERT INTO public.activity VALUES (118, 1798286313, 1, 2, 'sale_step', 1, 'B-S-000001', NULL, NULL, '{"step":"at_gate"}', NULL);
INSERT INTO public.activity VALUES (119, 1798286313, 1, 2, 'sale_step_back', 1, 'B-S-000001', NULL, NULL, '{"step":"arrived"}', NULL);
INSERT INTO public.activity VALUES (120, 1798286313, 1, 2, 'expense', 2, 'B-E-000002', NULL, 40, '{"category":"Tea"}', NULL);
INSERT INTO public.activity VALUES (121, 1798286313, 1, 2, 'void', 1, 'B-E-000001', NULL, 90, '{"date":"2026-12-26","entered_by":"owner","of":"expense","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (122, 1798286313, 1, 2, 'cash_move', 2, 'B-C-000002', 'Shop A', 30, '{"direction":"out"}', NULL);
INSERT INTO public.activity VALUES (123, 1798286313, 1, 2, 'void', 1, 'B-C-000001', NULL, 50, '{"date":"2026-12-26","entered_by":"owner","of":"cash_move","reason":"typed wrong"}', '{undone}');
INSERT INTO public.activity VALUES (124, 1798286313, 2, 2, 'cash_count', NULL, NULL, NULL, 2117, '{"date":"2026-12-26","expected_cents":7633}', NULL);
INSERT INTO public.activity VALUES (125, 1798286313, 1, 1, 'product_link', 4, 'CUPBOX Cups', 'CUP Cup', NULL, '{"units":6}', NULL);
INSERT INTO public.activity VALUES (126, 1798286313, 1, 1, 'product_link', 3, 'PENBOX Pens', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (127, 1798286313, 1, 1, 'account_change', 2, 'clerk', NULL, NULL, '{"changes":{"can_add_customers":[true,false],"can_check_stock":[true,false],"can_close_day":[true,false],"can_collect_debts":[true,false],"can_correct_purchases":[true,false],"can_discount":[true,false],"can_enter_expenses":[true,false],"can_fix_recent_vouchers":[true,false],"can_handle_orders":[true,false],"can_purchase":[true,false],"can_receive_goods":[true,false],"can_record_attendance":[true,false],"can_see_other_shops_stock":[true,false],"can_sell":[true,false],"can_take_returns":[true,false],"can_transfer":[true,false]}}', NULL);
INSERT INTO public.activity VALUES (128, 1798286313, 1, 2, 'attendance', 2, 'At home', NULL, NULL, '{"status":"came"}', NULL);
INSERT INTO public.activity VALUES (129, 1798286313, 1, 2, 'attendance_answer', 1, 'At work', NULL, NULL, '{"answer":"allowed","note":"ill"}', NULL);
INSERT INTO public.activity VALUES (130, 1798286313, 1, 2, 'late_scan', 2, 'At home', NULL, NULL, '{"scanned_at":1798286253}', NULL);
INSERT INTO public.activity VALUES (131, 1798286313, 1, 2, 'badge', 2, 'At home', NULL, NULL, '{"own_card":true}', NULL);
INSERT INTO public.activity VALUES (132, 1798286313, 1, 2, 'attendance_correction', 1, 'At work', NULL, NULL, '{"date":"2026-12-26","reason":"mixed up"}', NULL);
INSERT INTO public.activity VALUES (133, 1798286313, 1, 2, 'arrival', 3, NULL, 'Someone new', NULL, NULL, NULL);
INSERT INTO public.activity VALUES (134, 1798286313, 1, 2, 'owed_delivered', 1, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (135, 1798286313, 1, 2, 'bank_statement', 2, 'Account', NULL, NULL, '{"found":1,"new":1}', NULL);
INSERT INTO public.activity VALUES (136, 1798286313, 1, 2, 'order_start', 1, NULL, 'At work', NULL, '{"stage":"gather"}', NULL);
INSERT INTO public.activity VALUES (137, 1798286313, 1, 2, 'order_back', 2, NULL, NULL, NULL, '{"reason":"missing","status":"checked"}', NULL);
INSERT INTO public.activity VALUES (138, 1798286313, 1, 2, 'order_cancel', 2, NULL, 'Someone', NULL, '{"reason":"not wanted"}', NULL);
INSERT INTO public.activity VALUES (139, 1798286313, 1, 2, 'stock_check_answer', 1, 'PEN Pen', NULL, NULL, '{"note":"entered twice"}', NULL);
INSERT INTO public.activity VALUES (140, 1798286313, 1, 2, 'order_finish', 4, NULL, 'At work', NULL, '{"status":"gathered"}', NULL);
INSERT INTO public.activity VALUES (141, 1798286313, 1, 2, 'delivery_done', 1, NULL, NULL, NULL, '{"orders":1}', NULL);
INSERT INTO public.activity VALUES (142, 1798286313, 1, 2, 'parked_delete', 1, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (143, 1798286313, 1, 2, 'customer_change', 1, 'Someone', NULL, NULL, '{"changes":{"address":["","Here"]}}', NULL);
INSERT INTO public.activity VALUES (144, 1798286313, 1, 2, 'shop_change', 2, 'Shop B', NULL, NULL, '{"changes":{"default_price_level":[1,2],"sell_without_stock":[true,false],"takes_all_payments":[false,true]}}', NULL);
INSERT INTO public.activity VALUES (145, 1798286313, 1, 2, 'order_change', 1, NULL, 'Someone', NULL, '{"changes":{"sales":[null,["B-S-000002"]],"urgent":[false,true]}}', NULL);
INSERT INTO public.activity VALUES (146, 1798286313, 1, 2, 'order_settled', 4, NULL, NULL, NULL, '{"settled":true}', NULL);
INSERT INTO public.activity VALUES (147, 1798286313, 1, 2, 'new_book', 3, 'Grade 6', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (148, 1798286313, 1, 2, 'new_book_change', 1, 'Grade 5', NULL, NULL, '{"changes":{"about":["","Maths"],"expected_on":[null,"2030-01-01"],"message":["","Dear {name}"],"price_cents":[null,700],"product_id":null}}', NULL);
INSERT INTO public.activity VALUES (149, 1798286313, 1, 2, 'new_book_customers', 2, 'Grade 8', NULL, NULL, '{"added":1,"groups":["Schools"]}', NULL);
INSERT INTO public.activity VALUES (150, 1798286313, 1, 2, 'new_book_customers', 1, 'Grade 5', NULL, NULL, '{"removed":1}', NULL);
INSERT INTO public.activity VALUES (151, 1798286313, 1, 2, 'new_book_told', 1, 'Grade 5', 'Someone', NULL, '{"customers":1,"told":true}', NULL);
INSERT INTO public.activity VALUES (152, 1798286313, 1, 2, 'new_book_answer', 1, 'Grade 5', 'Other customer', NULL, '{"answer":"order","qty":3}', NULL);
INSERT INTO public.activity VALUES (153, 1798286313, 1, 2, 'new_book_answer', 1, 'Grade 5', 'Someone', NULL, '{"answer":"order","qty":5,"was":"order","was_qty":2}', NULL);
INSERT INTO public.activity VALUES (154, 1798286313, 1, 2, 'customer_group', 2, 'Novels', NULL, NULL, NULL, NULL);
INSERT INTO public.activity VALUES (155, 1798286313, 1, 2, 'customer_group_members', 1, 'Schools', NULL, NULL, '{"added":1,"removed":1}', NULL);
INSERT INTO public.activity VALUES (156, 1798286313, 1, 2, 'expense', 3, 'B-E-000003', NULL, 60, '{"category":"Rent"}', NULL);
INSERT INTO public.activity VALUES (157, 1798286313, 1, 2, 'arrival', 4, NULL, 'Someone', NULL, NULL, NULL);
INSERT INTO public.activity VALUES (158, 1798286313, 1, 2, 'photo_remove', 1, NULL, NULL, NULL, '{"of":"product"}', NULL);
INSERT INTO public.agent_calls VALUES (1, 1, 1, 'look', '{}');
INSERT INTO public.agent_codes VALUES ('code', 1, 1, 'client', 'https://example.com', 'challenge', 2);
INSERT INTO public.agent_tokens VALUES ('token', 1, 1, 2, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.agents VALUES (1, 1, 'Helper', true, true, true, false, 1, 2, NULL);
INSERT INTO public.arrivals VALUES (1, 2, '2026-12-26', 1798286312, 1, 1, NULL, NULL, 1, NULL, NULL, 'van', NULL, NULL);
INSERT INTO public.arrivals VALUES (2, 2, '2026-12-26', 1798286312, 1, 1, NULL, NULL, 8, NULL, NULL, 'van', NULL, NULL);
INSERT INTO public.arrivals VALUES (3, 2, '2026-12-26', 1798286313, 1, NULL, 'Someone new', NULL, NULL, NULL, NULL, '', NULL, NULL);
INSERT INTO public.arrivals VALUES (4, 2, '2026-12-26', 1798286313, 1, 1, NULL, NULL, NULL, NULL, NULL, '', NULL, NULL);
INSERT INTO public.attendance VALUES (2, 2, '2026-12-26', 2, 1798286313, NULL, NULL);
INSERT INTO public.attendance VALUES (1, 1, '2026-12-26', 2, NULL, NULL, NULL);
INSERT INTO public.attendance_events VALUES (1, 1, 'came', 1798286312, 2, '', 1, 1798286312);
INSERT INTO public.attendance_events VALUES (2, 1, 'asked', 1798286312, 2, '', 1, 1798286312);
INSERT INTO public.attendance_events VALUES (3, 2, 'came', 1798286313, 2, '', 1, 1798286313);
INSERT INTO public.attendance_events VALUES (4, 1, 'allowed', 1798286312, 2, 'ill', 1, 1798286313);
INSERT INTO public.attendance_events VALUES (5, 1, 'corrected_came', NULL, 2, 'mixed up', 1, 1798286313);
INSERT INTO public.attendance_events VALUES (6, 1, 'corrected_left', NULL, 2, 'mixed up', 1, 1798286313);
INSERT INTO public.bank_accounts VALUES (1, 1, 2, 'Account', '2020-01-01', NULL);
INSERT INTO public.bank_imports VALUES (1, 1, 1798286303, 1798286312, 1, 1798286312, NULL, NULL);
INSERT INTO public.bank_imports VALUES (2, 1, 1798286214, 1798286313, 1, 1798286313, NULL, NULL);
INSERT INTO public.bank_lines VALUES (1, 1, 1798286311, '2026-12-26', 700, 'S', 'R', '8220647431217205a5cfce734bafaf192837310560e4425a89bf466e846277f9', 1, 1);
INSERT INTO public.bank_lines VALUES (2, 1, 1798286311, '2026-12-26', 41, 'S', 'R', '56761aceee61103077ecf485229d28c3f256542d5e2ec3fbe503c281f46a2ba3', 1, 1);
INSERT INTO public.bank_lines VALUES (3, 1, 1798286311, '2026-12-26', 42, 'S', 'R', 'bfaa15a1b9bc2311f8b799b611e2c5c59e06aa722545bfc24d0cc53ca0ce8017', 1, 1);
INSERT INTO public.bank_lines VALUES (4, 1, 1798286263, '2026-12-26', 700, 'T', '', 'e940c6a20907bcfcb50123a77db482bec7730d136931be7bb58aa7da564295fa', 1, 2);
INSERT INTO public.bank_match_items VALUES (1, 3, NULL, false);
INSERT INTO public.bank_match_items VALUES (1, NULL, 1, false);
INSERT INTO public.bank_match_items VALUES (2, 5, NULL, true);
INSERT INTO public.bank_match_items VALUES (2, NULL, 2, true);
INSERT INTO public.bank_matches VALUES (1, 'exact', NULL, NULL, 1798286312, 1798286313, NULL, 'payment_undone');
INSERT INTO public.bank_matches VALUES (2, 'exact', NULL, NULL, 1798286313, NULL, NULL, NULL);
INSERT INTO public.broken_checks VALUES (1, 1, 'good', 1, '', 1, 1, '2026-12-26');
INSERT INTO public.cash_counts VALUES (1, 2, '2026-12-26', 1, 2117, 0, 0, 1, 1798286312, NULL, NULL, NULL, NULL);
INSERT INTO public.cash_counts VALUES (2, 2, '2026-12-26', 2117, 7633, 0, 0, 2, 1798286313, NULL, NULL, NULL, NULL);
INSERT INTO public.cash_moves VALUES (2, 'B-C-000002', 2, 2, 1, 1, '2026-12-26', 30, '', false, false);
INSERT INTO public.cash_moves VALUES (1, 'B-C-000001', 2, 2, 1, 1, '2026-12-26', 50, '', true, false);
INSERT INTO public.counters VALUES (2, 'T', 2);
INSERT INTO public.counters VALUES (2, 'PR', 4);
INSERT INTO public.counters VALUES (2, 'SR', 3);
INSERT INTO public.counters VALUES (3, 'R', 2);
INSERT INTO public.counters VALUES (3, 'S', 2);
INSERT INTO public.counters VALUES (2, 'R', 7);
INSERT INTO public.counters VALUES (2, 'S', 6);
INSERT INTO public.counters VALUES (2, 'RT', 4);
INSERT INTO public.counters VALUES (2, 'SP', 4);
INSERT INTO public.counters VALUES (2, 'P', 5);
INSERT INTO public.counters VALUES (1, 'T', 1);
INSERT INTO public.counters VALUES (2, 'C', 2);
INSERT INTO public.counters VALUES (2, 'E', 3);
INSERT INTO public.customer_group_members VALUES (1, 2);
INSERT INTO public.customer_groups VALUES (1, 1, 2, 'Schools', true);
INSERT INTO public.customer_groups VALUES (2, 1, 2, 'Novels', true);
INSERT INTO public.customers VALUES (2, 1, 'Other customer', '0912', '', NULL, 'othercustomer', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.customers VALUES (1, 2, 'Someone', '0912345678', 'Here', NULL, 'someone', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.day_totals VALUES (3, '2026-12-26', 2, 5700, 0, 5700, 0, 0, 5700, 0, 0, 6, 1917, 0, 0, 136, 0);
INSERT INTO public.day_totals VALUES (1, '2026-12-26', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 333, 0, 0);
INSERT INTO public.day_totals VALUES (2, '2020-01-01', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
INSERT INTO public.day_totals VALUES (2, '2026-12-26', 6, 26000, 3659, 19041, 7900, 3100, 19041, 100, 0, 35, 12566, 2403, 0, 1376, -15);
INSERT INTO public.day_totals VALUES (2, '2020-01-02', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
INSERT INTO public.deliveries VALUES (1, 2, '2026-12-26', 1798286312, 1, 1, '', 1798286313, NULL, NULL);
INSERT INTO public.delivery_orders VALUES (1, 3, false);
INSERT INTO public.delivery_photos VALUES (1, 1, 'photo');
INSERT INTO public.expenses VALUES (2, 'B-E-000002', 2, 1, '2026-12-26', 'Tea', '', 40, 1, false);
INSERT INTO public.expenses VALUES (1, 'B-E-000001', 2, 1, '2026-12-26', 'Rent', '', 90, 1, true);
INSERT INTO public.expenses VALUES (3, 'B-E-000003', 2, 1, '2026-12-26', 'Rent', '', 60, 1, false);
INSERT INTO public.known_costs VALUES (1, 9, 3161, true);
INSERT INTO public.known_costs VALUES (2, 5, 1000, true);
INSERT INTO public.late_scans VALUES (1, 2, 2, false, 1798286252, true, 1, 1798286312, NULL, NULL, NULL, NULL);
INSERT INTO public.late_scans VALUES (2, 2, 2, false, 1798286253, true, 1, 1798286313, NULL, NULL, NULL, NULL);
INSERT INTO public.new_book_customers VALUES (2, 1, 1798286313, NULL, NULL, NULL, NULL, '', 0, NULL, NULL, NULL);
INSERT INTO public.new_book_customers VALUES (1, 2, 1798286313, NULL, NULL, 'order', 3, 'blue', 1, 1798286313, 1, NULL);
INSERT INTO public.new_book_customers VALUES (1, 1, 1798286312, 1798286313, 1, 'order', 5, '', 2, 1798286313, 1, NULL);
INSERT INTO public.new_books VALUES (2, 1, 2, '2026-12-26', 1798286312, 1, 'Grade 8', '', '', NULL, NULL, NULL, NULL);
INSERT INTO public.new_books VALUES (3, 1, 2, '2026-12-26', 1798286313, 1, 'Grade 6', '', '', 500, NULL, NULL, NULL);
INSERT INTO public.new_books VALUES (1, 2, 2, '2026-12-26', 1798286312, 1, 'Grade 5', 'Maths', 'Dear {name}', 700, '2030-01-01', 2, NULL);
INSERT INTO public.offline_differences VALUES (1, 5, 'price', 2, 700, 1000, NULL, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (2, 5, 'below_zero', 2, NULL, NULL, -1, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (3, 5, 'clock', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (4, 7, 'price', 1, 1000, 1100, NULL, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (5, 7, 'drawer_counted', NULL, NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (6, 9, 'price', 1, 1000, 1100, NULL, NULL, NULL, NULL);
INSERT INTO public.offline_differences VALUES (7, 9, 'below_zero', 1, NULL, NULL, -2, NULL, NULL, NULL);
INSERT INTO public.offline_passes VALUES (1, '06e091427292f086a9ddf52b33b5846883f9f2034762a79d4de447fba748885a', 'B-T1', 2, 2, '2026-12-26', 1798286312, 0);
INSERT INTO public.offline_passes VALUES (2, 'e56eb983dfa19675190c5d3d0db7ad1a6547f85c245d61be2693de41b783c219', 'C-T2', 1, 3, '2026-12-26', 1798286312, 0);
INSERT INTO public.offline_sales VALUES (7, 1, 1, 'B-T1-1', 1798286313, 1798286313, true, NULL, NULL);
INSERT INTO public.offline_sales VALUES (9, 2, 1, 'C-T2-1', 1798286313, 1798286313, true, NULL, NULL);
INSERT INTO public.offline_sales VALUES (5, 2, 9, 'C-T2-9', 5, 1798286312, false, 1, 1798286313);
INSERT INTO public.old_debt_changes VALUES (1, 6, 1, 1798286312, 0, 1000);
INSERT INTO public.old_debt_changes VALUES (2, 11, 1, 1798286313, 0, 700);
INSERT INTO public.old_debt_changes VALUES (3, 12, 1, 1798286313, 0, 500);
INSERT INTO public.old_supplier_debt_changes VALUES (1, 4, 1, 1798286312, 0, 1000);
INSERT INTO public.old_supplier_debt_changes VALUES (2, 5, 1, 1798286313, 0, 700);
INSERT INTO public.old_supplier_debt_changes VALUES (3, 6, 1, 1798286313, 0, 500);
INSERT INTO public.order_lines VALUES (1, 1, 1, 2, NULL, 1);
INSERT INTO public.order_lines VALUES (2, 2, 1, 2, NULL, 1);
INSERT INTO public.order_lines VALUES (3, 3, 1, 2, NULL, 1);
INSERT INTO public.order_lines VALUES (4, 4, 1, 2, NULL, 1);
INSERT INTO public.order_sales VALUES (1, 2);
INSERT INTO public.order_work VALUES (1, 2, 'gather', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (2, 2, 'check', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (3, 2, 'pack', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (4, 3, 'gather', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (5, 3, 'check', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (6, 3, 'pack', 1, 1, '2026-12-26', 1798286312, 1798286312, false, NULL, NULL);
INSERT INTO public.order_work VALUES (8, 1, 'gather', 1, 1, '2026-12-26', 1798286313, NULL, false, NULL, NULL);
INSERT INTO public.order_work VALUES (9, 2, 'back', NULL, 1, '2026-12-26', 1798286313, 1798286313, false, NULL, 'missing');
INSERT INTO public.order_work VALUES (7, 4, 'gather', 1, 1, '2026-12-26', 1798286312, 1798286313, false, NULL, NULL);
INSERT INTO public.orders VALUES (2, 6, 2, '2026-12-26', 1798286312, 1, 1, NULL, '', NULL, false, 'checked', 0, false, NULL, 'not wanted', 1, '2026-12-26');
INSERT INTO public.orders VALUES (3, 6, 2, '2026-12-26', 1798286312, 1, 1, NULL, '', NULL, false, 'delivered', 0, false, 1, NULL, NULL, '2026-12-26');
INSERT INTO public.orders VALUES (1, 3, 2, '2026-12-26', 1798286312, 1, 1, NULL, '', NULL, true, 'ordered', 1, false, NULL, NULL, NULL, NULL);
INSERT INTO public.orders VALUES (4, 3, 2, '2026-12-26', 1798286312, 1, 1, NULL, '', NULL, false, 'gathered', 0, true, NULL, NULL, NULL, NULL);
INSERT INTO public.owed_goods VALUES (1, 2, 2, '2026-12-26', 1798286312, 1, 1, 2, 'Chairs', NULL, false, 1798286313, 1, NULL, NULL, NULL);
INSERT INTO public.parked VALUES (3, 1, 'sale', 1, 1, 1, '{}', false);
INSERT INTO public.payment_methods VALUES (1, 1, 'Cash', true, true, false);
INSERT INTO public.payment_methods VALUES (2, 1, 'Bank', false, true, false);
INSERT INTO public.people VALUES (1, 1, 'At work', 2, '2020-01-01', 100, true, NULL);
INSERT INTO public.people VALUES (2, 3, 'At home', 2, '2020-01-01', 100, true, '1a4351bb34d40cb2073e99d9221a5a797d3e8fd0bef6cf631324029bc2f3129a');
INSERT INTO public.photo_files VALUES (71, '\x00', '\x00');
INSERT INTO public.photo_files VALUES (72, '\x00', '\x00');
INSERT INTO public.photo_files VALUES (73, '\x00', '\x00');
INSERT INTO public.photo_links VALUES (2, 73, 'product', 1, NULL, '2026-12-26', 0, 1, NULL, NULL);
INSERT INTO public.photo_links VALUES (3, 71, 'new_book', 3, 2, '2026-12-26', 1798286313, 1, NULL, NULL);
INSERT INTO public.photo_links VALUES (4, 71, 'expense', 3, 2, '2026-12-26', 1798286313, 1, NULL, NULL);
INSERT INTO public.photo_links VALUES (5, 71, 'arrival', 4, 2, '2026-12-26', 1798286313, 1, NULL, NULL);
INSERT INTO public.photo_links VALUES (1, 72, 'product', 1, NULL, '2026-12-26', 0, 1, 1798286313, 1);
INSERT INTO public.photos VALUES (72, 2, 1, 0, 1, 1, 1, '72', false);
INSERT INTO public.photos VALUES (73, 2, 1, 0, 1, 1, 1, '73', false);
INSERT INTO public.photos VALUES (71, 2, 1, 0, 1, 1, 1, '71', false);
INSERT INTO public.price_changes VALUES (2, 1, 1, NULL, 1000, 1, 1798286312);
INSERT INTO public.price_changes VALUES (3, 1, 2, NULL, 900, 1, 1798286312);
INSERT INTO public.price_changes VALUES (5, 2, 1, NULL, 1000, 1, 1798286312);
INSERT INTO public.price_changes VALUES (6, 2, 2, NULL, 900, 1, 1798286312);
INSERT INTO public.price_changes VALUES (8, 3, 1, NULL, 1000, 1, 1798286312);
INSERT INTO public.price_changes VALUES (9, 3, 2, NULL, 900, 1, 1798286312);
INSERT INTO public.price_changes VALUES (11, 4, 1, NULL, 1000, 1, 1798286312);
INSERT INTO public.price_changes VALUES (12, 4, 2, NULL, 900, 1, 1798286312);
INSERT INTO public.price_changes VALUES (15, 2, 5, NULL, 700, 1, 1798286312);
INSERT INTO public.price_changes VALUES (16, 2, 5, 700, 800, 1, 1798286312);
INSERT INTO public.price_changes VALUES (17, 1, 1, 1000, 1100, 1, 1798286313);
INSERT INTO public.price_changes VALUES (18, 1, 2, 900, 1000, 1, 1798286313);
INSERT INTO public.price_changes VALUES (19, 2, 1, 1000, 1100, 1, 1798286313);
INSERT INTO public.price_changes VALUES (20, 2, 2, 900, 1000, 1, 1798286313);
INSERT INTO public.price_changes VALUES (21, 1, 2, 1000, 950, 1, 1798286313);
INSERT INTO public.price_copies VALUES (1, 'Before', 1, 1798286312, NULL, '{1,1,2,2,2,3,3,4,4}', '{1,2,1,2,5,1,2,1,2}', '{1000,900,1000,900,700,1000,900,1000,900}', '{3}', '{1}', '{10}', 4);
INSERT INTO public.price_copies VALUES (2, '', 1, 1798286313, '{"changed_prices":4,"changed_products":2,"levels":[1,2],"percent_hundredths":1000}', '{1,1,2,2,2,3,3,4,4}', '{1,2,1,2,5,1,2,1,2}', '{1000,900,1000,900,800,1000,900,1000,900}', '{3}', '{1}', '{10}', 4);
INSERT INTO public.prices VALUES (3, 1, 1000);
INSERT INTO public.prices VALUES (3, 2, 900);
INSERT INTO public.prices VALUES (4, 1, 1000);
INSERT INTO public.prices VALUES (4, 2, 900);
INSERT INTO public.prices VALUES (2, 5, 800);
INSERT INTO public.prices VALUES (1, 1, 1100);
INSERT INTO public.prices VALUES (2, 1, 1100);
INSERT INTO public.prices VALUES (2, 2, 1000);
INSERT INTO public.prices VALUES (1, 2, 950);
INSERT INTO public.products VALUES (2, 'CUP', NULL, 'Cup', NULL, NULL, NULL, 'pcs', 'pcs', 1, true, 'cup
cup
', NULL, 1, 0, 4, NULL);
INSERT INTO public.products VALUES (4, 'CUPBOX', NULL, 'Cups', NULL, NULL, NULL, 'pcs', 'pcs', 1, true, 'cups
cupbox
', 2, 6, 52, 22, NULL);
INSERT INTO public.products VALUES (3, 'PENBOX', NULL, 'Pens', NULL, NULL, NULL, 'pcs', 'pcs', 1, true, 'pens
penbox
', NULL, 1, 0, 23, NULL);
INSERT INTO public.products VALUES (1, 'PEN', NULL, 'Pen', NULL, NULL, NULL, 'pcs', 'pcs', 1, true, 'pen
pen
', NULL, 1, 0, 25, 'photos/73');
INSERT INTO public.purchase_lines VALUES (1, 1, 1, 11, 11, 333, 3663, 6, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (3, 2, 1, 5, 5, 401, 2005, 4, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (4, 2, 2, 3, 3, 211, 633, 3, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (5, 3, 2, 3, 3, 211, 633, 0, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (2, 1, 2, 3, 3, 211, 633, 1, 0, 0, false, NULL, 1, 2, 422, NULL);
INSERT INTO public.purchase_lines VALUES (6, 7, 2, 2, 2, 199, 398, 2, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (7, 7, 1, 9, 9, 350, 3150, 11, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_lines VALUES (8, 8, 2, 5, 5, 200, 1000, 0, 0, 0, false, NULL, 1, 0, 0, NULL);
INSERT INTO public.purchase_return_lines VALUES (1, 1, NULL, 1, 1, false, 1, 320, 320, 333, 333, NULL, 1);
INSERT INTO public.purchase_return_lines VALUES (2, 2, NULL, 1, 1, false, 1, 320, 320, 333, 333, NULL, 1);
INSERT INTO public.purchase_return_lines VALUES (3, 3, 2, 2, 2, false, 2, NULL, 422, 422, 422, NULL, 1);
INSERT INTO public.purchase_return_lines VALUES (4, 4, NULL, 1, 1, false, 1, 400, 400, 402, 333, NULL, 1);
INSERT INTO public.purchase_returns VALUES (3, 'B-PR-000003', 2, 1, 1, 1, '2026-12-26', 1798286313, 422, 0, 422, NULL, false, NULL);
INSERT INTO public.purchase_returns VALUES (4, 'B-PR-000004', 2, 1, NULL, 1, '2026-12-26', 1798286313, 400, 200, 200, NULL, false, NULL);
INSERT INTO public.purchase_returns VALUES (2, 'B-PR-000002', 2, 2, NULL, 1, '2026-12-26', 1798286312, 320, 100, 220, NULL, false, NULL);
INSERT INTO public.purchase_returns VALUES (1, 'B-PR-000001', 2, 1, NULL, 1, '2026-12-26', 1798286312, 320, 0, 0, NULL, true, '2026-12-26');
INSERT INTO public.purchases VALUES (1, 'B-P-000001', 2, 1, 1, '2026-12-26', 1798286312, 4296, 7, false, 0, NULL, 4296, 0, 1, '2026-12-26', false);
INSERT INTO public.purchases VALUES (3, 'B-P-000003', 2, 1, 1, '2026-12-26', 1798286312, 633, 0, false, 0, NULL, 633, 0, 1, '2026-12-26', false);
INSERT INTO public.purchases VALUES (4, 'OLD A-1', 2, 1, 1, '2020-01-02', 1798286312, 1000, 0, false, 0, NULL, 0, 622, 1, '2020-01-02', true);
INSERT INTO public.purchases VALUES (5, 'OLD A-2', 2, 2, 1, '2020-01-03', 1798286313, 700, 0, false, 0, NULL, 0, 220, 1, '2020-01-03', true);
INSERT INTO public.purchases VALUES (7, 'B-P-000004', 2, 1, 1, '2026-12-26', 1798286313, 3548, 13, false, 0, NULL, 3548, 0, 1, '2026-12-26', false);
INSERT INTO public.purchases VALUES (8, 'B-P-000005', 2, 1, 1, '2026-12-26', 1798286313, 1000, 0, false, 0, NULL, 0, 0, 1, '2026-12-26', false);
INSERT INTO public.purchases VALUES (2, 'B-P-000002', 2, 1, 1, '2026-12-26', 1798286312, 2638, 7, true, 0, NULL, 0, 0, 1, '2026-12-26', false);
INSERT INTO public.purchases VALUES (6, 'OLD A-3', 2, 1, 1, '2020-01-01', 1798286313, 500, 0, false, 0, NULL, 0, 0, 1, '2020-01-01', true);
INSERT INTO public.receipt_shares VALUES (4, 3, 1000);
INSERT INTO public.receipt_shares VALUES (4, 4, 500);
INSERT INTO public.receipt_shares VALUES (5, 4, 41);
INSERT INTO public.receipts VALUES (1, 'B-R-000001', 2, 1, NULL, 1, '2026-12-26', 1000, 1, false);
INSERT INTO public.receipts VALUES (2, 'B-R-000002', 2, 2, NULL, 1, '2026-12-26', 5000, 1, false);
INSERT INTO public.receipts VALUES (5, 'B-R-000005', 2, NULL, 2, 1, '2026-12-26', 41, 2, false);
INSERT INTO public.receipts VALUES (6, 'C-R-000001', 3, 5, NULL, 1, '2026-12-26', 700, 1, false);
INSERT INTO public.receipts VALUES (7, 'B-R-000006', 2, 7, NULL, 2, '2026-12-26', 12000, 1, false);
INSERT INTO public.receipts VALUES (9, 'C-R-000002', 3, 9, NULL, 1, '2026-12-26', 5000, 1, false);
INSERT INTO public.receipts VALUES (10, 'B-R-000007', 2, 10, NULL, 2, '2026-12-26', 1000, 1, false);
INSERT INTO public.receipts VALUES (4, 'B-R-000004', 2, NULL, 2, 1, '2026-12-26', 1500, 1, true);
INSERT INTO public.receipts VALUES (3, 'B-R-000003', 2, 1, NULL, 1, '2026-12-26', 700, 2, true);
INSERT INTO public.requests VALUES ('lab-key-setup-18', 'cf3d51e5605df99e9868cf4ea7a0e0fbc35b3c62c55cdc9a6d969003a41f5bdc', '{"on_hand":7}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-19', '843caba363beb6b4be6f9e610e1258ee827c66eb026d81f29fd8585aba7ed768', '{"on_hand":3}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-20', '5ab632f06fb82fe351a5339763772452d62b3736a3e62aeee01fe60a9b2b668b', '{"credited_cents":0,"discount_cents":0,"due_cents":0,"freight_cents":7,"goods_cents":4296,"id":1,"lines":[{"amount_cents":3663,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":6,"landed_unit_cost_cents":333,"product_id":1,"qty":11,"stock_qty":11,"unit_freight_cents":0,"voucher_discount_cents":0},{"amount_cents":633,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":1,"landed_unit_cost_cents":211,"product_id":2,"qty":3,"stock_qty":3,"unit_freight_cents":0,"voucher_discount_cents":0}],"number":"B-P-000001","paid_cents":4296,"subtotal_cents":4296}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-21', '7fddca12fb93a86b79e7181ef56881547fdbac012d7eef6931d2a6b203c76907', '{"credited_cents":0,"discount_cents":0,"due_cents":2638,"freight_cents":7,"goods_cents":2638,"id":2,"lines":[{"amount_cents":2005,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":4,"landed_unit_cost_cents":401,"product_id":1,"qty":5,"stock_qty":5,"unit_freight_cents":0,"voucher_discount_cents":0},{"amount_cents":633,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":3,"landed_unit_cost_cents":212,"product_id":2,"qty":3,"stock_qty":3,"unit_freight_cents":1,"voucher_discount_cents":0}],"number":"B-P-000002","paid_cents":0,"subtotal_cents":2638}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-22', 'db817babda055fd6697b8ec40f755164dfda32bdab4e750952808e5238ba2409', '{"due_cents":2138,"number":"B-SP-000002"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-25', 'a65283f25d739e76e4422f4a009973befbeb5cb92fa891a85bd52564ba59929e', '{"credited_cents":220,"id":1,"number":"B-PR-000001","open_cents":0,"received_cents":100,"total_cents":320}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-26', 'd691d9fffc77f04b237f206ff279200568a40f4b1e8d0dd84769f11a3f9b6fce', '{"credited_cents":0,"id":2,"number":"B-PR-000002","open_cents":220,"received_cents":100,"total_cents":320}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-28', 'e8975e217b1a292258bd4a266fe2170133ccb316ab282c77c82a57de6c63e2d7', '{"discount_cents":0,"due_cents":4000,"id":1,"number":"B-S-000001","paid_cents":1000,"subtotal_cents":5000,"total_cents":5000}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-29', 'be5bf3e3845c14bdf1ea0d10ded561c638942504f8ba2ef864f6baeaabcf3786', '{"discount_cents":0,"due_cents":0,"id":2,"number":"B-S-000002","paid_cents":5000,"subtotal_cents":5000,"total_cents":5000}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-32', '92bb0b5afbfee2b71c386dfe2c83134b8b721b0e84f4e5f9eb714e665b538300', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-33', '8af9aacdba9b4f683996d7b82b82515846dd438ae2dd041419f72fc6da220c0e', '{"due_cents":3300,"number":"B-R-000003"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-36', 'af673e1af6ab9b86cebdf675b78e84bcddeb3caf051d27648879f11e96f9a82c', '{"credited_cents":0,"discount_cents":0,"due_cents":0,"freight_cents":0,"goods_cents":633,"id":3,"lines":[{"amount_cents":633,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":0,"landed_unit_cost_cents":211,"product_id":2,"qty":3,"stock_qty":3,"unit_freight_cents":0,"voucher_discount_cents":0}],"number":"B-P-000003","paid_cents":633,"subtotal_cents":633}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-37', 'db6d7454bc3ffc5039a3a4b4aa18cddf2371a6cc36008c5ef91ffecf58e3dcb3', '{"discount_cents":0,"due_cents":1000,"id":3,"number":"B-S-000003","paid_cents":0,"subtotal_cents":1000,"total_cents":1000}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-38', '41f6ad916f0363081014a06aa21a4658f534e3a2416c14a37c355e1786afb2ef', '{"discount_cents":0,"due_cents":2000,"id":4,"number":"B-S-000004","paid_cents":0,"subtotal_cents":2000,"total_cents":2000}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-39', '08f0c773ee103b9d25b09870e15baa3c434075d62450a824f0290db04639b761', '{"due_cents":1500,"id":4,"number":"B-R-000004","sales":[{"amount_cents":1000,"date":"2026-12-26","due_cents":0,"number":"B-S-000003","sale_id":3},{"amount_cents":500,"date":"2026-12-26","due_cents":1500,"number":"B-S-000004","sale_id":4}]}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-40', '30dd0308a86250ed237f2f5a3624de975abac572228c623d19002c30dc6e2b85', '{"credits":[{"amount_cents":1000,"date":"2026-12-26","number":"B-S-000001","sale_id":1}],"id":1,"number":"B-RT-000001","refund_cents":0,"total_cents":1000}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-42', '26807c0a0982c8af83a49243b996b80a57208758e93fb673d6123f3523620d13', '{"id":1,"number":"B-T-000001"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-43', '26807c0a0982c8af83a49243b996b80a57208758e93fb673d6123f3523620d13', '{"id":2,"number":"B-T-000002"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-44', '1ef5496e2d497ef794d0a5c27ba957b2ab7081114f9a8d5d74c5d1daf6548326', '{"id":2,"lines":[{"code":"PEN","counted_qty":1,"different":true,"extra_qty":0,"missing_qty":1,"name":"Pen","product_id":1,"requested_qty":null,"sent_qty":2,"unit":"pcs"},{"code":"CUP","counted_qty":2,"different":true,"extra_qty":1,"missing_qty":0,"name":"Cup","product_id":2,"requested_qty":null,"sent_qty":1,"unit":"pcs"}]}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-45', 'b3b1121e1190b683fd3d06ad1239d96169e72d9a85933222522e122b89ea2afc', '{"id":1,"number":"B-E-000001"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-47', 'f39fde92527f44f2184ddee688bfa095a8a3155e4aa52ff7498ce819726cea22', '{"id":1,"number":"B-C-000001"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-49', '5606bbc03bd249e49fca70507e294c6ace5b687bbb4a0ab7148173fbfd2e20ce', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-50', '70f92c5ac7366873bf4366a887c3caa1c4eb175ebc4720a410aa5b3fef45a849', '{"id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-51', 'a31858bde96ec2f7cd4c2d8566ea1f4678441c2de3dafc89521e06ab9083ddfb', '{"date":"2026-12-26","shop_id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-54', 'c97077bead54c28ac6c19f82edf3407774b9a4b8562939816c87d427a6d52b9a', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-55', 'e5345ac967f2a7aea8f8f6caaa0dc79651bf691e4df18b3133e0ec0025dc38bb', '{"id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-56', 'b413f2e52a5d8b2c6817b0ec7718bffb41979c462f76ca7764a153be2e12f11c', '{"at":1798286312,"event_id":1,"person":{"id":1,"name":"At work"},"status":"came"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-57', '835eb7a0d0ae8cc127ca268674f9bccb01cce73348ec25f4c51466880a4dc381', '{"at":1798286312,"event_id":2,"person":{"id":1,"name":"At work"},"status":"asked"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-59', 'c8a3c5050133e8d292392682ca1bb7f98c475aeb83c9f79160cca7f3ca06c63f', '{"id":1,"person":{"id":2,"name":"At home"}}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-61', '34df1429fe8b2a7216a6b6c5d605f2b008e7cb0b306a04b5ece2e343a5a03ce3', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-63', '34df1429fe8b2a7216a6b6c5d605f2b008e7cb0b306a04b5ece2e343a5a03ce3', '{"id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-64', 'de2d7c8afd978f8a9f835fed819fd529f5fca04e2f3d1a8a4e64792cfb4d3125', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-65', 'c3d61942b75d23d4571c649008a8e1c78769352de9d614c301844b45e2c95ff9', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-66', '08a50a274aa4f938902b0dd99337ec0d66aaab0b0391402fb00c1ac955675e00', '{"found":1,"id":1,"known":0,"new":3}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-70', '6710cbe52913ef9dd8ea636674a740af8d74d651042e6bfd1301b56fce83caca', '{"due_cents":1459,"id":5,"number":"B-R-000005","sales":[{"amount_cents":41,"date":"2026-12-26","due_cents":1459,"number":"B-S-000004","sale_id":4}]}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-71', '4bc5ab988ea22d603e362a9ab810c07755af6c5e0c33df6c49b632a0bef76db8', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-72', '4bc5ab988ea22d603e362a9ab810c07755af6c5e0c33df6c49b632a0bef76db8', '{"id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-73', 'd3767e14e32cc023ec657b2b8c35f01488b1f001fa11e1296c11a24a42a0d6fc', '{"id":2,"person":{"id":1,"name":"At work"},"stage":"gather"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-74', '7ffd4ed6eaf3869eb6aa2f525772c5955de87887909cf0b6ab268e98dc48ce8e', '{"id":2,"status":"gathered"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-75', 'b8fa3b61f65c62e646329d27e04672b89d3782369135419a251a568e9f09173a', '{"id":2,"person":{"id":1,"name":"At work"},"stage":"check"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-76', '75ba8eb21dea573a3d07a448769b861942bc76364e315d5dfde7a24d6eedcbe1', '{"id":2,"status":"checked"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-77', '546956adb61524dcdca1f06922c2b0b680427e48093f1d209214d3eb98d5c2d5', '{"id":2,"person":{"id":1,"name":"At work"},"stage":"pack"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-78', 'b9d0f54ee12853ed0600a37093c3d632f6e6543c0c4e349d5f4c210b54a70f38', '{"id":2,"status":"packed"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-79', '4bc5ab988ea22d603e362a9ab810c07755af6c5e0c33df6c49b632a0bef76db8', '{"id":3}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-80', '1dfa6d98a3db33f03e8282a81b898a85d26e45524fa55348193dde0788a8f5b4', '{"id":3,"person":{"id":1,"name":"At work"},"stage":"gather"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-81', 'e8e8109c12c421e84f76925b1076d2f2b7cf113996954a44587a15ee4968a3b6', '{"id":3,"status":"gathered"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-82', 'ad99cc293a6fa3883d82ab530899b57a36d90035542a3229e9945a37d0705981', '{"id":3,"person":{"id":1,"name":"At work"},"stage":"check"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-83', 'a270adef23af5d946792bd81fb7ec2ed1dd410958cb0f8cf9d637f1fd6a8f8b9', '{"id":3,"status":"checked"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-84', '0fa6178b8273e4d206fa245596427fe7550706ee18d54f16a31bc4e105daca69', '{"id":3,"person":{"id":1,"name":"At work"},"stage":"pack"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-85', '3c46e3bdaf2acf55423d690ffea3c960885510cbac7145f323118fe83e38dca5', '{"id":3,"status":"packed"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-86', '4bc5ab988ea22d603e362a9ab810c07755af6c5e0c33df6c49b632a0bef76db8', '{"id":4}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-87', 'f9b03b80c9117369ccf7753d1d184686bcc03f3390b967ba80f2dc7e6a17ef61', '{"id":4,"person":{"id":1,"name":"At work"},"stage":"gather"}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-88', 'c7081e9a4800976110e763450f0fa4d04e50df5b568af7b42a542b78c0e318d5', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-89', '19c2df8889d2ca622cec981c4481ff492c7d3c065147088652c0dddccfe326d3', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-91', '10b98e11dae8c428703cf1ab6a5e04a4d88da4e2e83e9ae659931c88ae67f263', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-92', 'f13c8b6dd355999280c1c33c712c68c6996bfd3ce999844661141e2f04704563', '{"id":2}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-95', '2cc9728fe5d1aa2469c1638a5f20d341ff6494ed70b58b471e60bc3af889244a', '{"differs":1,"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-99', '12ef5957cb2851ac8cdd8c8db23d50d4b89c24faff8aad6a1f8843f4f3074baa', '{"id":5,"number":"C-S-000001","offline_number":"C-T2-9","total_cents":700}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-100', '7b4bfbd8df5e50ec74d6c21c474b6a63fd584c36e247a7fdc7156627e0cb5e9e', '{"ids":[6]}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-101', 'd84eba7e6768b84bf501f7f7b8f2193a7388805f72d2c00b314c220bc211ee42', '{"ids":[4]}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-setup-103', '42720488c17f4dc10030fecb3581f38b68cb2336df76dd5c134dae858043410e', '{"id":1}', 1798286312);
INSERT INTO public.requests VALUES ('lab-key-k0', 'b3cace39e6f75e4f0dd8fbc67fc0fabc30d519f4e07f73acb35f04e17b5e7154', '{"credited_cents":422,"id":3,"number":"B-PR-000003","open_cents":0,"received_cents":0,"total_cents":422}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k1', '712c56356dd5eaf72ac468ae2599d81ff117da5a876a46ef6ad931d03eff8b58', '{"credited_cents":200,"id":4,"number":"B-PR-000004","open_cents":0,"received_cents":200,"total_cents":400}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k3', 'c221f9797b7b5cc3505f8fc662b003e985f6a2261080935bade4462f6df7fbce', '{"changed_prices":4,"changed_products":2,"copy_id":2,"not_in_copy":0,"packs_left":1,"same_prices":0}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k8', '5b9be66c7d1ef294f48ddb402670d791988b8aedd7eb311b2be7f853b911510d', '{"id":7,"number":"B-S-000005","offline_number":"B-T1-1","total_cents":12000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k10', '3a580b85617003db0ebb732402bb0024ce1ca9b9f2e46103d581fb278936079e', '{"id":9,"number":"C-S-000002","offline_number":"C-T2-1","total_cents":5000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k14', '48fee92baebc11e7da9db67703f55cfe71171297760b8b776df19963cfd988a4', '{"discount_cents":0,"due_cents":0,"id":10,"number":"B-S-000006","paid_cents":1000,"subtotal_cents":1000,"total_cents":1000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k16', '92ffb139c7d220b7a610903927c8fd7e00dc01d44e1f18a877b148a1508f2338', '{"credits":[{"amount_cents":1000,"date":"2020-01-02","number":"OLD A-1","sale_id":6},{"amount_cents":2300,"date":"2026-12-26","number":"B-S-000001","sale_id":1}],"id":2,"number":"B-RT-000002","refund_cents":700,"total_cents":4000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k18', '2190f2de16c4e97b04dc7ca055cfd83a9e413dcbfe99558336e1a8369b56a576', '{"credits":[],"id":3,"number":"B-RT-000003","refund_cents":2000,"total_cents":2000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k21', 'edbe63152ccd62a512aa4424e12f6567d7c2dcbe65de345c95d771f32ac302b2', '{"ids":[11,12]}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k23', '0cbaa5f3a4568251f1fe6cbb1a466f08eb1a381a6e0c5e35b7a883e30b1c4a0a', '{"ids":[5,6]}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k25', '10d8ae195ac3758572cb0ca66a5b9bbe1a6e96e4f46bd0846a4e6b846b03db35', '{"credits":[{"amount_cents":500,"date":"2020-01-01","number":"OLD A-3","sale_id":12}],"id":4,"number":"B-RT-000004","refund_cents":400,"total_cents":900}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k26', 'f7d4076015b985013e8486b06d241eae083fb50bd08195f1cbb587d7bfb34b23', '{"id":4,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k27', '65b5d59731dd5f01304eaa9983a8f89f551483836b7d00ec7988fbc67d43ec48', '{"id":3,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k28', '883201dd7c324f6d0e2c8422d0560300deedbe60c0e4ac8a4051a3f51c5c39d7', '{"credited_cents":0,"discount_cents":0,"due_cents":0,"freight_cents":13,"goods_cents":3548,"id":7,"lines":[{"amount_cents":398,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":2,"landed_unit_cost_cents":200,"product_id":2,"qty":2,"stock_qty":2,"unit_freight_cents":1,"voucher_discount_cents":0},{"amount_cents":3150,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":11,"landed_unit_cost_cents":351,"product_id":1,"qty":9,"stock_qty":9,"unit_freight_cents":1,"voucher_discount_cents":0}],"number":"B-P-000004","paid_cents":3548,"subtotal_cents":3548}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k29', 'e3cb7326e95852876705e9bafb3c4c8065f6a4019cf25ce8813fca55914e2386', '{"credited_cents":0,"discount_cents":0,"due_cents":1000,"freight_cents":0,"goods_cents":1000,"id":8,"lines":[{"amount_cents":1000,"base_unit_cost_cents":null,"discount_cents":0,"foc":false,"freight_cents":0,"landed_unit_cost_cents":200,"product_id":2,"qty":5,"stock_qty":5,"unit_freight_cents":0,"voucher_discount_cents":0}],"number":"B-P-000005","paid_cents":0,"subtotal_cents":1000}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k33', '3f21f50c74d85dd69e0397da4cc041ed9006fddec4cfe1d731276524f672fda2', '{"id":2,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k37', '28563ce700fb7ed0ad8677980306f93baafc570503bb446ae2ca678563fa7e53', '{"id":1,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k38', '50fc3dfcd70d2ef4730ea405d451efb8b17d7ce14d211237b1cd8a726ac27e46', '{"id":1,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k39', '177c6c39024cc52710f568770a3d8672ed73864a805244435db5accd1a71f116', '{"id":3,"number":"A-T-000001"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k40', 'd016a1953303271b4dac2a0a9e0dfe76cd6955b6a50c00a8e29607b893936080', '{"id":1,"lines":[{"code":"PEN","counted_qty":2,"different":false,"extra_qty":0,"missing_qty":0,"name":"Pen","product_id":1,"requested_qty":null,"sent_qty":2,"unit":"pcs"},{"code":"CUP","counted_qty":1,"different":false,"extra_qty":0,"missing_qty":0,"name":"Cup","product_id":2,"requested_qty":null,"sent_qty":1,"unit":"pcs"}]}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k42', 'ac45d085e4bf3deaf4dcefadf85b501a8ca95af1a923358e84a9902831844cc0', '{"id":2,"lines":[{"code":"PEN","counted_qty":1,"different":true,"extra_qty":0,"missing_qty":1,"name":"Pen","product_id":1,"requested_qty":null,"sent_qty":2,"unit":"pcs"},{"code":"CUP","counted_qty":2,"different":false,"extra_qty":0,"missing_qty":0,"name":"Cup","product_id":2,"requested_qty":null,"sent_qty":2,"unit":"pcs"}]}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k44', '33e9badc444563ff220bf81a7cf4328ea0e9737739b1fc8031b2dc79b472a0f4', '{"id":1,"left_qty":0}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k47', '338888b19ce7c00ed8747c2db9a219b4b4f38a2066fd50b1891f68a62b95542d', '{"id":2}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k49', '77a37f83f9e3b5eebd1ade1eaddf83c3bb6daadc9041be75dfa7fe892a776370', '{"id":2,"number":"B-E-000002"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k50', 'be8da0d2e7a612a9430feef3b4f91cb8ccdb9819875560ee9392bc6da711b877', '{"id":1,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k51', 'cd032ed74c4d51ce27f42b3704eb3a499f2d9fcfc95c9d4188b974c5a442e41d', '{"id":2,"number":"B-C-000002"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k52', '2234dfcabf3139e2022a366737481e607a6dfede4056e1c3c4e03ba1ce3da140', '{"id":1,"voided":true}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k53', '47fdbd228175ab507fb1fab3b1d2fe71a882667116e88ec03c4af24c482d9fe5', '{"date":"2026-12-26","shop_id":2}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k59', '9653ee8a8ff43c5f23fc6dcd0b9fdfb565d8176adf24185e90fa86f0dca1db32', '{"at":1798286313,"event_id":3,"person":{"id":2,"name":"At home"},"status":"came"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k60', '773697e75548ef1d8ad172b94d6fba625b2d76162a8e0ef810545b457207e156', '{"added":0}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k62', 'fdc02f25e23de9c0517c967644456991c15b13d6637998e79882a8c752419126', '{"id":2,"person":{"id":2,"name":"At home"}}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k66', '6334f3571b2279ad81472f4dc47f2238d9137acb539e9b9cf2e52a30c43bfd49', '{"id":3}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k69', 'c2486475eb15c8414809438720892b0a176412692f411dd0d4eef5c1cb0543f2', '{"found":1,"id":2,"known":0,"new":1}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k74', '793a13778c60599dca6d3933b6663073a803d18bffbc2969d044d77e1ea9dc28', '{"id":1,"person":{"id":1,"name":"At work"},"stage":"gather"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k75', '5300ad56b3376c0651e1fbfb921d977fe1357033d7edef464bf58f00517fa816', '{"id":2,"status":"checked"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k81', '60f9d1a2c9c49fa9da46555efd45d0e5dbb69cba11f2c85d97661a2d819351a5', '{"id":4,"status":"gathered"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k94', '8a966a1fcc7fe685ea7e4d56975c2da22b4cec249e47b988b603eb955bb36b61', '{"id":3}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k103', 'fa51680b61f8c2a81b1b07aaf7683aa4ac7946beda1ee60d5e4c63df0b6e89be', '{"id":2}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k107', '11bef4bdadb6d51b5ca75888ed8f0a7966f13c1adec5fc249f2ea4d155743956', '{"id":3,"number":"B-E-000003"}', 1798286313);
INSERT INTO public.requests VALUES ('lab-key-k108', 'd2922c3f7d50b087766261a5d0e2c5a02c758a6aa450398028030a53bd1a7acc', '{"id":4}', 1798286313);
INSERT INTO public.right_costs VALUES (8, 4002);
INSERT INTO public.right_costs VALUES (10, 1570);
INSERT INTO public.right_costs VALUES (11, 3335);
INSERT INTO public.right_costs VALUES (6, 422);
INSERT INTO public.said_sellers VALUES (3, 1, 4);
INSERT INTO public.said_sellers VALUES (1, 1, 4);
INSERT INTO public.said_sellers VALUES (2, 2, NULL);
INSERT INTO public.said_sellers VALUES (3, 2, NULL);
INSERT INTO public.said_sellers VALUES (1, 2, NULL);
INSERT INTO public.sale_credits VALUES (1, 1, 1000);
INSERT INTO public.sale_credits VALUES (2, 6, 1000);
INSERT INTO public.sale_credits VALUES (2, 1, 2300);
INSERT INTO public.sale_credits VALUES (4, 12, 500);
INSERT INTO public.sale_lines VALUES (2, 1, 2, 1, 1000, 1000, 1000, 211, 0, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (4, 2, 2, 1, 1000, 1000, 1000, 211, 0, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (5, 3, 2, 1, 1000, 1000, 1000, 212, 0, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (6, 4, 2, 2, 1000, 1000, 2000, 424, 0, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (7, 5, 2, 1, 1000, 700, 700, 211, 0, NULL, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (8, 7, 1, 12, 1100, 1000, 12000, 4821, 0, NULL, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (10, 9, 1, 5, 1100, 1000, 5000, 1706, 0, NULL, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (11, 10, 3, 1, 1000, 1000, 1000, 4018, 0, 1, 0, 0, false, 1, 10);
INSERT INTO public.sale_lines VALUES (1, 1, 1, 4, 1000, 1000, 4000, 1334, 4, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_lines VALUES (3, 2, 1, 4, 1000, 1000, 4000, 1335, 3, 1, 0, 0, false, NULL, 1);
INSERT INTO public.sale_return_lines VALUES (2, 2, 1, 1, 4, 4000, 1334, NULL, 1, false, 0);
INSERT INTO public.sale_return_lines VALUES (3, 3, 3, 1, 2, 2000, 668, NULL, 1, false, 0);
INSERT INTO public.sale_return_lines VALUES (4, 4, NULL, 1, 1, 900, 401, NULL, 1, false, 0);
INSERT INTO public.sale_return_lines VALUES (1, 1, 3, 1, 1, 1000, 0, NULL, 1, true, 0);
INSERT INTO public.sale_returns VALUES (1, 'B-RT-000001', 2, 2, 1, 1, '2026-12-26', 1798286312, 1000, 0, 0, 1);
INSERT INTO public.sale_returns VALUES (2, 'B-RT-000002', 2, 1, 1, 1, '2026-12-26', 1798286313, 4000, 1334, 700, 1);
INSERT INTO public.sale_returns VALUES (3, 'B-RT-000003', 2, 2, 1, 1, '2026-12-26', 1798286313, 2000, 668, 2000, 1);
INSERT INTO public.sale_returns VALUES (4, 'B-RT-000004', 2, NULL, 1, 1, '2026-12-26', 1798286313, 900, 401, 400, 1);
INSERT INTO public.sale_steps VALUES (2, 1, 'at_gate', 1798286313, 1, NULL, NULL);
INSERT INTO public.sale_steps VALUES (1, 1, 'arrived', 1798286312, 1, 1798286313, 1);
INSERT INTO public.sales VALUES (5, 'C-S-000001', 3, NULL, 1, '2026-12-26', 1798286312, 700, 0, 700, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (7, 'B-S-000005', 2, NULL, 2, '2026-12-26', 1798286313, 12000, 0, 12000, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (9, 'C-S-000002', 3, NULL, 1, '2026-12-26', 1798286313, 5000, 0, 5000, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (10, 'B-S-000006', 2, NULL, 2, '2026-12-26', 1798286313, 1000, 0, 1000, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (6, 'OLD A-1', 2, 1, 1, '2020-01-02', 1798286312, 1000, 0, 0, 1000, 0, NULL, true);
INSERT INTO public.sales VALUES (2, 'B-S-000002', 2, 1, 1, '2026-12-26', 1798286312, 5000, 3000, 5000, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (11, 'OLD A-2', 2, 2, 1, '2020-01-03', 1798286313, 700, 0, 0, 0, 0, NULL, true);
INSERT INTO public.sales VALUES (12, 'OLD A-3', 2, 1, 1, '2020-01-01', 1798286313, 500, 0, 0, 500, 0, NULL, true);
INSERT INTO public.sales VALUES (3, 'B-S-000003', 2, 2, 1, '2026-12-26', 1798286312, 1000, 0, 0, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (4, 'B-S-000004', 2, 2, 1, '2026-12-26', 1798286312, 2000, 0, 41, 0, 0, NULL, false);
INSERT INTO public.sales VALUES (1, 'B-S-000001', 2, 1, 1, '2026-12-26', 1798286312, 5000, 4000, 1000, 3300, 0, NULL, false);
INSERT INTO public.schema_version VALUES (26);
INSERT INTO public.sessions VALUES ('1b8155dabb4e4fff0e3c1ee79977288cbbf356b10ebb2a782e8c49086d651af4', 1, NULL, 1798343912);
INSERT INTO public.sessions VALUES ('aaf0e7b21186211f582f7381c9b37c82b9b9f28734f9839cfc7cb30a3c0f358f', 1, 1, 1798343912);
INSERT INTO public.sessions VALUES ('678d8b2e063f3144447378f9144dfd1aaa3b5678572936d020da01a983cb67ff', 1, 2, 1798343912);
INSERT INTO public.sessions VALUES ('790e6b7af66d9a0a9b7b8e0b60ec092ae33a663e1e734c585db722613423a91c', 1, 3, 1798343912);
INSERT INTO public.sessions VALUES ('4d9e7623acafd365bbfc9fec82a11c00aa06154c86f7cee7bb7288d8319d48e2', 2, 2, 1798343912);
INSERT INTO public.shops VALUES (1, 2, 'A', 'Shop A', 4, 1, true, true, false, false, 0, 0, true, false, '', '', '', '');
INSERT INTO public.shops VALUES (3, 2, 'C', 'Shop C', 4, 1, true, false, false, false, 0, 0, true, false, '', '', '', '');
INSERT INTO public.shops VALUES (2, 3, 'B', 'Shop B', 4, 2, true, false, true, false, 0, 0, true, false, '', '', '', '');
INSERT INTO public.short_names VALUES (1, 1, 'pn', 'pen', true);
INSERT INTO public.stock VALUES (3, 2, -1, -211, '{}', 22, DEFAULT);
INSERT INTO public.stock VALUES (2, 1, -9, -3003, '{}', 41, DEFAULT);
INSERT INTO public.stock VALUES (1, 2, 3, 622, '{2,422,1,200}', 45, DEFAULT);
INSERT INTO public.stock VALUES (2, 2, 3, 600, '{3,600}', 46, DEFAULT);
INSERT INTO public.stock VALUES (1, 1, 3, 1000, '{1,334,2,666}', 47, DEFAULT);
INSERT INTO public.stock VALUES (3, 1, -2, -667, '{}', 27, DEFAULT);
INSERT INTO public.stock_adjustments VALUES (1, 1, 1, 1, '2026-12-26', 1798286312, 'opening', 7, 301, '');
INSERT INTO public.stock_adjustments VALUES (2, 3, 1, 1, '2026-12-26', 1798286312, 'opening', 3, 301, '');
INSERT INTO public.stock_check_lines VALUES (1, 1, 2, 1, 1, 2, 20, NULL, 'accepted', 1, 1798286313, 'entered twice');
INSERT INTO public.stock_check_people VALUES (1, 1);
INSERT INTO public.stock_checks VALUES (1, 2, '2026-12-26', 1798286312, 1, '', NULL);
INSERT INTO public.stock_moves VALUES (1, 1, 1, '2026-12-26', 'opening', NULL, NULL, 7, 2107, 1, false, 1798286312, 1);
INSERT INTO public.stock_moves VALUES (2, 3, 1, '2026-12-26', 'opening', NULL, NULL, 3, 903, 1, false, 1798286312, 2);
INSERT INTO public.stock_moves VALUES (3, 2, 1, '2026-12-26', 'purchase', 1, NULL, 11, 3669, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (4, 2, 2, '2026-12-26', 'purchase', 1, NULL, 3, 634, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (5, 2, 1, '2026-12-26', 'purchase', 2, NULL, 5, 2009, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (6, 2, 2, '2026-12-26', 'purchase', 2, NULL, 3, 636, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (7, 2, 1, '2026-12-26', 'purchase_return', 1, 1, -1, -333, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (8, 2, 1, '2026-12-26', 'purchase_return', 2, 2, -1, -333, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (9, 2, 1, '2026-12-26', 'sale', 1, 1, -4, -1334, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (10, 2, 2, '2026-12-26', 'sale', 1, 2, -1, -211, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (11, 2, 1, '2026-12-26', 'sale', 2, 3, -4, -1335, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (12, 2, 2, '2026-12-26', 'sale', 2, 4, -1, -211, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (13, 2, 2, '2026-12-26', 'purchase', 3, NULL, 3, 633, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (14, 2, 2, '2026-12-26', 'sale', 3, 5, -1, -212, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (15, 2, 2, '2026-12-26', 'sale', 4, 6, -2, -424, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (16, 2, 1, '2026-12-26', 'transfer', 1, NULL, -2, -735, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (17, 2, 2, '2026-12-26', 'transfer', 1, NULL, -1, -212, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (18, 2, 1, '2026-12-26', 'transfer', 2, NULL, -2, -804, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (19, 2, 2, '2026-12-26', 'transfer', 2, NULL, -1, -211, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (20, 1, 1, '2026-12-26', 'transfer', 2, NULL, 1, 402, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (21, 1, 2, '2026-12-26', 'transfer', 2, NULL, 1, 211, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (22, 3, 2, '2026-12-26', 'sale', 5, 7, -1, -211, 1, false, 1798286312, NULL);
INSERT INTO public.stock_moves VALUES (23, 2, 2, '2026-12-26', 'purchase_return', 3, 3, -2, -422, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (24, 2, 1, '2026-12-26', 'purchase_return', 4, 4, -1, -402, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (25, 2, 1, '2026-12-26', 'sale', 7, 8, -12, -4821, 2, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (27, 3, 1, '2026-12-26', 'sale', 9, 10, -5, -1706, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (28, 2, 1, '2026-12-26', 'sale', 10, 11, -10, -4018, 2, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (29, 2, 1, '2026-12-26', 'return', 2, 2, 4, 1334, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (30, 2, 1, '2026-12-26', 'correction', 2, NULL, 0, 273, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (31, 2, 1, '2026-12-26', 'return', 3, 3, 2, 668, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (32, 2, 1, '2026-12-26', 'correction', 3, NULL, 0, 135, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (33, 2, 1, '2026-12-26', 'return', 4, 4, 1, 401, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (34, 2, 2, '2026-12-26', 'purchase', 7, NULL, 2, 400, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (35, 2, 1, '2026-12-26', 'purchase', 7, NULL, 9, 3161, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (36, 2, 1, '2026-12-26', 'correction', 7, NULL, 0, 455, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (37, 2, 2, '2026-12-26', 'purchase', 8, NULL, 5, 1000, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (38, 2, 1, '2026-12-26', 'void', 2, NULL, -5, -2009, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (39, 2, 2, '2026-12-26', 'void', 2, NULL, -3, -636, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (40, 1, 1, '2026-12-26', 'transfer_correction', 2, NULL, 0, -69, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (41, 2, 1, '2026-12-26', 'transfer_correction', 2, NULL, 0, 205, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (42, 2, 1, '2026-12-26', 'correction', 2, NULL, 0, 478, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (43, 3, 1, '2026-12-26', 'correction', 2, NULL, 0, 136, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (44, 2, 2, '2026-12-26', 'transfer_correction', 2, NULL, 0, 1, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (45, 2, 2, '2026-12-26', 'correction', 2, NULL, 0, 35, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (46, 2, 1, '2026-12-26', 'purchase_return', 1, 1, 1, 333, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (47, 1, 1, '2026-12-26', 'transfer', 3, NULL, -8, -2440, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (48, 1, 1, '2026-12-26', 'transfer', 1, NULL, 2, 667, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (49, 1, 2, '2026-12-26', 'transfer', 1, NULL, 1, 211, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (50, 2, 2, '2026-12-26', 'transfer', 2, NULL, -1, -200, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (51, 1, 2, '2026-12-26', 'transfer', 2, NULL, 1, 200, 1, false, 1798286313, NULL);
INSERT INTO public.stock_moves VALUES (52, 1, 1, '2026-12-26', 'count', NULL, 1, 1, 333, 1, false, 1798286313, NULL);
INSERT INTO public.supplier_credits VALUES (3, 4, 422);
INSERT INTO public.supplier_credits VALUES (4, 4, 200);
INSERT INTO public.supplier_credits VALUES (2, 5, 220);
INSERT INTO public.supplier_payments VALUES (1, 'B-SP-000001', 2, 1, 1, '2026-12-26', 4296, 1, false);
INSERT INTO public.supplier_payments VALUES (3, 'B-SP-000003', 2, 3, 1, '2026-12-26', 633, 1, false);
INSERT INTO public.supplier_payments VALUES (4, 'B-SP-000004', 2, 7, 1, '2026-12-26', 3548, 1, false);
INSERT INTO public.supplier_payments VALUES (2, 'B-SP-000002', 2, 2, 1, '2026-12-26', 500, 1, true);
INSERT INTO public.supplier_refunds VALUES (2, 'B-SR-000002', 2, 2, 1, '2026-12-26', 100, 1, false);
INSERT INTO public.supplier_refunds VALUES (3, 'B-SR-000003', 2, 4, 1, '2026-12-26', 200, 1, false);
INSERT INTO public.supplier_refunds VALUES (1, 'B-SR-000001', 2, 1, 1, '2026-12-26', 100, 1, true);
INSERT INTO public.suppliers VALUES (1, 1, 'Someone', '0912345678', '', 'someone', NULL, NULL, NULL);
INSERT INTO public.suppliers VALUES (2, 1, 'Another', '0987654321', '', 'another', NULL, NULL, NULL);
INSERT INTO public.transfer_events VALUES (1, 2, 1, 'counted', 1, '', 1, 1798286312);
INSERT INTO public.transfer_events VALUES (2, 2, 2, 'counted', 2, '', 1, 1798286312);
INSERT INTO public.transfer_events VALUES (3, 1, 1, 'counted', 2, '', 1, 1798286313);
INSERT INTO public.transfer_events VALUES (4, 1, 2, 'counted', 1, '', 1, 1798286313);
INSERT INTO public.transfer_events VALUES (5, 2, 2, 'corrected', 2, '', 1, 1798286313);
INSERT INTO public.transfer_lines VALUES (3, 2, 1, NULL, 2, 1, 334, '{1,334}', 1, 1, 0);
INSERT INTO public.transfer_lines VALUES (7, 3, 1, NULL, 8, 8, 2440, '{7,2107,1,333}', NULL, 0, 0);
INSERT INTO public.transfer_lines VALUES (1, 1, 1, NULL, 2, 0, 0, '{}', 2, 2, 0);
INSERT INTO public.transfer_lines VALUES (2, 1, 2, NULL, 1, 0, 0, '{}', 1, 1, 0);
INSERT INTO public.transfer_lines VALUES (4, 2, 2, NULL, 2, 0, 0, '{}', 2, 2, 0);
INSERT INTO public.transfers VALUES (3, 'A-T-000001', 1, 2, 1, '2026-12-26', '2026-12-26');
INSERT INTO public.transfers VALUES (1, 'B-T-000001', 2, 1, 1, '2026-12-26', '2026-12-26');
INSERT INTO public.transfers VALUES (2, 'B-T-000002', 2, 1, 1, '2026-12-26', '2026-12-26');
INSERT INTO public.user_shops VALUES (2, 2);
INSERT INTO public.users VALUES (1, 1, 'owner', '$argon2id$v=19$m=7168,t=5,p=1$iV74zVJMPMgz+P4zSED9Kg$DelpByZUW4EafZyo8rVMkM+7QcohRxgnS9h0xoyesao', 'owner', false, false, false, false, true, true, true, true, true, true, true, true, true, true, false, false, false, false, false, false, false, false, false, false, true, false, false, true, true, true, true, false);
INSERT INTO public.users VALUES (2, 3, 'clerk', '$argon2id$v=19$m=7168,t=5,p=1$gftpiz9P625nG/j5ksdTCw$T8MCUUj+5Le33ePXRdnr1kIc7sujCRS+81i2gCPKjGg', 'staff', false, false, false, false, true, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false);
INSERT INTO public.voids VALUES (1, 'receipt', 4, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (2, 'receipt', 3, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (3, 'purchase', 2, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (4, 'supplier_refund', 1, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (5, 'purchase_return', 1, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (6, 'expense', 1, 1, 'typed wrong', 1798286313);
INSERT INTO public.voids VALUES (7, 'cash_move', 1, 1, 'typed wrong', 1798286313);
INSERT INTO public.work_hours VALUES (2, 0, 1439);
SELECT pg_catalog.setval('public.activity_id_seq', 158, true);
SELECT pg_catalog.setval('public.agent_calls_id_seq', 1, true);
SELECT pg_catalog.setval('public.agents_id_seq', 1, true);
SELECT pg_catalog.setval('public.arrivals_id_seq', 4, true);
SELECT pg_catalog.setval('public.attendance_events_id_seq', 6, true);
SELECT pg_catalog.setval('public.attendance_id_seq', 4, true);
SELECT pg_catalog.setval('public.bank_accounts_id_seq', 1, true);
SELECT pg_catalog.setval('public.bank_imports_id_seq', 2, true);
SELECT pg_catalog.setval('public.bank_lines_id_seq', 4, true);
SELECT pg_catalog.setval('public.bank_matches_id_seq', 2, true);
SELECT pg_catalog.setval('public.broken_checks_id_seq', 1, true);
SELECT pg_catalog.setval('public.cash_counts_id_seq', 2, true);
SELECT pg_catalog.setval('public.cash_moves_id_seq', 2, true);
SELECT pg_catalog.setval('public.customer_groups_id_seq', 2, true);
SELECT pg_catalog.setval('public.customers_id_seq', 2, true);
SELECT pg_catalog.setval('public.deliveries_id_seq', 1, true);
SELECT pg_catalog.setval('public.delivery_photos_id_seq', 1, true);
SELECT pg_catalog.setval('public.expenses_id_seq', 3, true);
SELECT pg_catalog.setval('public.late_scans_id_seq', 2, true);
SELECT pg_catalog.setval('public.new_books_id_seq', 3, true);
SELECT pg_catalog.setval('public.offline_differences_id_seq', 7, true);
SELECT pg_catalog.setval('public.offline_passes_id_seq', 2, true);
SELECT pg_catalog.setval('public.old_debt_changes_id_seq', 3, true);
SELECT pg_catalog.setval('public.old_supplier_debt_changes_id_seq', 3, true);
SELECT pg_catalog.setval('public.order_lines_id_seq', 4, true);
SELECT pg_catalog.setval('public.order_work_id_seq', 9, true);
SELECT pg_catalog.setval('public.orders_id_seq', 4, true);
SELECT pg_catalog.setval('public.owed_goods_id_seq', 1, true);
SELECT pg_catalog.setval('public.parked_id_seq', 3, true);
SELECT pg_catalog.setval('public.payment_methods_id_seq', 2, true);
SELECT pg_catalog.setval('public.people_id_seq', 2, true);
SELECT pg_catalog.setval('public.photo_links_id_seq', 5, true);
SELECT pg_catalog.setval('public.price_copies_id_seq', 2, true);
SELECT pg_catalog.setval('public.product_versions', 25, true);
SELECT pg_catalog.setval('public.products_id_seq', 4, true);
SELECT pg_catalog.setval('public.purchase_lines_id_seq', 8, true);
SELECT pg_catalog.setval('public.purchase_return_lines_id_seq', 4, true);
SELECT pg_catalog.setval('public.purchase_returns_id_seq', 4, true);
SELECT pg_catalog.setval('public.purchases_id_seq', 8, true);
SELECT pg_catalog.setval('public.receipts_id_seq', 10, true);
SELECT pg_catalog.setval('public.sale_lines_id_seq', 11, true);
SELECT pg_catalog.setval('public.sale_return_lines_id_seq', 4, true);
SELECT pg_catalog.setval('public.sale_returns_id_seq', 4, true);
SELECT pg_catalog.setval('public.sale_steps_id_seq', 2, true);
SELECT pg_catalog.setval('public.sales_id_seq', 12, true);
SELECT pg_catalog.setval('public.shops_id_seq', 3, true);
SELECT pg_catalog.setval('public.short_names_id_seq', 1, true);
SELECT pg_catalog.setval('public.stock_adjustments_id_seq', 2, true);
SELECT pg_catalog.setval('public.stock_changes', 47, true);
SELECT pg_catalog.setval('public.stock_check_lines_id_seq', 1, true);
SELECT pg_catalog.setval('public.stock_checks_id_seq', 1, true);
SELECT pg_catalog.setval('public.stock_moves_id_seq', 52, true);
SELECT pg_catalog.setval('public.supplier_payments_id_seq', 4, true);
SELECT pg_catalog.setval('public.supplier_refunds_id_seq', 3, true);
SELECT pg_catalog.setval('public.suppliers_id_seq', 2, true);
SELECT pg_catalog.setval('public.transfer_events_id_seq', 6, true);
SELECT pg_catalog.setval('public.transfer_lines_id_seq', 11, true);
SELECT pg_catalog.setval('public.transfers_id_seq', 3, true);
SELECT pg_catalog.setval('public.users_id_seq', 2, true);
SELECT pg_catalog.setval('public.voids_id_seq', 7, true);
ALTER TABLE ONLY public.activity
    ADD CONSTRAINT activity_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.agent_calls
    ADD CONSTRAINT agent_calls_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.agent_codes
    ADD CONSTRAINT agent_codes_pkey PRIMARY KEY (code_hash);
ALTER TABLE ONLY public.agent_tokens
    ADD CONSTRAINT agent_tokens_pkey PRIMARY KEY (token_hash);
ALTER TABLE ONLY public.agent_tokens
    ADD CONSTRAINT agent_tokens_refresh_hash_key UNIQUE (refresh_hash);
ALTER TABLE ONLY public.agents
    ADD CONSTRAINT agents_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.attendance_events
    ADD CONSTRAINT attendance_events_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.attendance
    ADD CONSTRAINT attendance_person_id_business_date_key UNIQUE (person_id, business_date);
ALTER TABLE ONLY public.attendance
    ADD CONSTRAINT attendance_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.bank_accounts
    ADD CONSTRAINT bank_accounts_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.bank_imports
    ADD CONSTRAINT bank_imports_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.bank_lines
    ADD CONSTRAINT bank_lines_account_id_mark_nth_key UNIQUE (account_id, mark, nth);
ALTER TABLE ONLY public.bank_lines
    ADD CONSTRAINT bank_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.bank_matches
    ADD CONSTRAINT bank_matches_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.broken_checks
    ADD CONSTRAINT broken_checks_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.cash_counts
    ADD CONSTRAINT cash_counts_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_number_key UNIQUE (number);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.counters
    ADD CONSTRAINT counters_pkey PRIMARY KEY (shop_id, kind);
ALTER TABLE ONLY public.customer_group_members
    ADD CONSTRAINT customer_group_members_pkey PRIMARY KEY (group_id, customer_id);
ALTER TABLE ONLY public.customer_groups
    ADD CONSTRAINT customer_groups_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.customers
    ADD CONSTRAINT customers_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.day_totals
    ADD CONSTRAINT day_totals_pkey PRIMARY KEY (shop_id, business_date);
ALTER TABLE ONLY public.deliveries
    ADD CONSTRAINT deliveries_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.delivery_orders
    ADD CONSTRAINT delivery_orders_pkey PRIMARY KEY (delivery_id, order_id);
ALTER TABLE ONLY public.delivery_photos
    ADD CONSTRAINT delivery_photos_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.expenses
    ADD CONSTRAINT expenses_number_key UNIQUE (number);
ALTER TABLE ONLY public.expenses
    ADD CONSTRAINT expenses_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.known_costs
    ADD CONSTRAINT known_costs_pkey PRIMARY KEY (product_id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_order_id_key UNIQUE (order_id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_pkey PRIMARY KEY (book_id, customer_id);
ALTER TABLE ONLY public.new_books
    ADD CONSTRAINT new_books_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.offline_differences
    ADD CONSTRAINT offline_differences_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.offline_passes
    ADD CONSTRAINT offline_passes_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.offline_passes
    ADD CONSTRAINT offline_passes_token_hash_key UNIQUE (token_hash);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_number_key UNIQUE (number);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_pass_id_place_key UNIQUE (pass_id, place);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_pkey PRIMARY KEY (sale_id);
ALTER TABLE ONLY public.old_debt_changes
    ADD CONSTRAINT old_debt_changes_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.old_supplier_debt_changes
    ADD CONSTRAINT old_supplier_debt_changes_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.order_lines
    ADD CONSTRAINT order_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.order_sales
    ADD CONSTRAINT order_sales_pkey PRIMARY KEY (order_id, sale_id);
ALTER TABLE ONLY public.order_sales
    ADD CONSTRAINT order_sales_sale_id_key UNIQUE (sale_id);
ALTER TABLE ONLY public.order_work
    ADD CONSTRAINT order_work_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.parked
    ADD CONSTRAINT parked_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.payment_methods
    ADD CONSTRAINT payment_methods_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.people
    ADD CONSTRAINT people_badge_hash_key UNIQUE (badge_hash);
ALTER TABLE ONLY public.people
    ADD CONSTRAINT people_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.photo_files
    ADD CONSTRAINT photo_files_pkey PRIMARY KEY (photo_id);
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_kind_of_id_photo_id_key UNIQUE (kind, of_id, photo_id);
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.photos
    ADD CONSTRAINT photos_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.photos
    ADD CONSTRAINT photos_user_id_hash_key UNIQUE (user_id, hash);
ALTER TABLE ONLY public.price_changes
    ADD CONSTRAINT price_changes_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.price_copies
    ADD CONSTRAINT price_copies_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.prices
    ADD CONSTRAINT prices_pkey PRIMARY KEY (product_id, level);
ALTER TABLE ONLY public.products
    ADD CONSTRAINT products_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.purchase_lines
    ADD CONSTRAINT purchase_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.purchase_return_lines
    ADD CONSTRAINT purchase_return_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_number_key UNIQUE (number);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_number_key UNIQUE (number);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.receipt_shares
    ADD CONSTRAINT receipt_shares_pkey PRIMARY KEY (receipt_id, sale_id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_number_key UNIQUE (number);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.requests
    ADD CONSTRAINT requests_pkey PRIMARY KEY (key);
ALTER TABLE ONLY public.right_costs
    ADD CONSTRAINT right_costs_pkey PRIMARY KEY (sale_line_id);
ALTER TABLE ONLY public.said_sellers
    ADD CONSTRAINT said_sellers_pkey PRIMARY KEY (product_id, supplier_id);
ALTER TABLE ONLY public.sale_credits
    ADD CONSTRAINT sale_credits_pkey PRIMARY KEY (return_id, sale_id);
ALTER TABLE ONLY public.sale_lines
    ADD CONSTRAINT sale_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.sale_return_lines
    ADD CONSTRAINT sale_return_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_number_key UNIQUE (number);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.sale_steps
    ADD CONSTRAINT sale_steps_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.sales
    ADD CONSTRAINT sales_number_key UNIQUE (number);
ALTER TABLE ONLY public.sales
    ADD CONSTRAINT sales_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.schema_version
    ADD CONSTRAINT schema_version_pkey PRIMARY KEY (version);
ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_pkey PRIMARY KEY (token_hash);
ALTER TABLE ONLY public.shops
    ADD CONSTRAINT shops_code_key UNIQUE (code);
ALTER TABLE ONLY public.shops
    ADD CONSTRAINT shops_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.short_names
    ADD CONSTRAINT short_names_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.stock_adjustments
    ADD CONSTRAINT stock_adjustments_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.stock_check_lines
    ADD CONSTRAINT stock_check_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.stock_check_people
    ADD CONSTRAINT stock_check_people_pkey PRIMARY KEY (check_id, person_id);
ALTER TABLE ONLY public.stock_checks
    ADD CONSTRAINT stock_checks_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.stock_moves
    ADD CONSTRAINT stock_moves_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.stock
    ADD CONSTRAINT stock_pkey PRIMARY KEY (product_id, shop_id);
ALTER TABLE ONLY public.supplier_credits
    ADD CONSTRAINT supplier_credits_pkey PRIMARY KEY (return_id, purchase_id);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_number_key UNIQUE (number);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_number_key UNIQUE (number);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.suppliers
    ADD CONSTRAINT suppliers_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.transfer_events
    ADD CONSTRAINT transfer_events_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.transfer_lines
    ADD CONSTRAINT transfer_lines_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.transfer_lines
    ADD CONSTRAINT transfer_lines_transfer_id_product_id_key UNIQUE (transfer_id, product_id);
ALTER TABLE ONLY public.transfers
    ADD CONSTRAINT transfers_number_key UNIQUE (number);
ALTER TABLE ONLY public.transfers
    ADD CONSTRAINT transfers_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.user_shops
    ADD CONSTRAINT user_shops_pkey PRIMARY KEY (user_id, shop_id);
ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.users
    ADD CONSTRAINT users_username_key UNIQUE (username);
ALTER TABLE ONLY public.voids
    ADD CONSTRAINT voids_kind_ref_id_key UNIQUE (kind, ref_id);
ALTER TABLE ONLY public.voids
    ADD CONSTRAINT voids_pkey PRIMARY KEY (id);
ALTER TABLE ONLY public.work_hours
    ADD CONSTRAINT work_hours_pkey PRIMARY KEY (shop_id);
CREATE INDEX activity_at ON public.activity USING btree (at, id);
CREATE INDEX activity_unusual ON public.activity USING btree (at, id) WHERE (unusual IS NOT NULL);
CREATE INDEX activity_user ON public.activity USING btree (user_id, at, id);
CREATE INDEX agent_calls_agent ON public.agent_calls USING btree (agent_id, at);
CREATE INDEX agent_calls_at ON public.agent_calls USING btree (at);
CREATE INDEX agent_tokens_follows ON public.agent_tokens USING btree (follows);
CREATE INDEX agent_tokens_sign_in ON public.agent_tokens USING btree (sign_in);
CREATE UNIQUE INDEX agents_person ON public.agents USING btree (user_id) WHERE ((ended_at IS NULL) AND (NOT has_key));
CREATE INDEX arrivals_day ON public.arrivals USING btree (shop_id, business_date, id);
CREATE INDEX arrivals_open ON public.arrivals USING btree (shop_id, id) WHERE ((purchase_id IS NULL) AND (cancelled_reason IS NULL));
CREATE INDEX arrivals_purchase ON public.arrivals USING btree (purchase_id);
CREATE INDEX attendance_asked ON public.attendance USING btree (asked_at) WHERE (asked_at IS NOT NULL);
CREATE INDEX attendance_day ON public.attendance USING btree (shop_id, business_date);
CREATE INDEX attendance_events_record ON public.attendance_events USING btree (attendance_id);
CREATE INDEX bank_accounts_method ON public.bank_accounts USING btree (method_id);
CREATE INDEX bank_imports_account ON public.bank_imports USING btree (account_id, to_at);
CREATE INDEX bank_lines_day ON public.bank_lines USING btree (business_date, account_id);
CREATE INDEX bank_lines_import ON public.bank_lines USING btree (import_id);
CREATE UNIQUE INDEX bank_match_items_line ON public.bank_match_items USING btree (line_id) WHERE active;
CREATE INDEX bank_match_items_match ON public.bank_match_items USING btree (match_id);
CREATE UNIQUE INDEX bank_match_items_receipt ON public.bank_match_items USING btree (receipt_id) WHERE active;
CREATE INDEX bank_matches_undone ON public.bank_matches USING btree (id) WHERE (undone_by IS NOT NULL);
CREATE INDEX broken_checks_date ON public.broken_checks USING btree (business_date);
CREATE INDEX broken_checks_line ON public.broken_checks USING btree (return_line_id);
CREATE INDEX cash_counts_day ON public.cash_counts USING btree (shop_id, business_date, id);
CREATE INDEX cash_moves_box ON public.cash_moves USING btree (shop_id) WHERE (box AND (NOT voided));
CREATE INDEX cash_moves_from ON public.cash_moves USING btree (from_shop_id, business_date);
CREATE INDEX cash_moves_to ON public.cash_moves USING btree (to_shop_id, business_date);
CREATE INDEX customer_group_members_customer ON public.customer_group_members USING btree (customer_id);
CREATE UNIQUE INDEX customer_groups_name_key ON public.customer_groups USING btree (shop_id, name) WHERE active;
CREATE INDEX customers_phone ON public.customers USING btree (phone);
CREATE INDEX deliveries_day ON public.deliveries USING btree (shop_id, business_date, id);
CREATE INDEX deliveries_open ON public.deliveries USING btree (shop_id, id) WHERE ((delivered_at IS NULL) AND (cancelled_reason IS NULL));
CREATE INDEX delivery_orders_order ON public.delivery_orders USING btree (order_id);
CREATE INDEX delivery_photos_delivery ON public.delivery_photos USING btree (delivery_id);
CREATE INDEX expenses_method ON public.expenses USING btree (method_id, shop_id, business_date);
CREATE INDEX expenses_shop_date ON public.expenses USING btree (shop_id, business_date, id);
CREATE INDEX late_scans_open ON public.late_scans USING btree (shop_id, at) WHERE (accepted IS NULL);
CREATE INDEX late_scans_person ON public.late_scans USING btree (person_id) WHERE (accepted IS NULL);
CREATE INDEX new_books_day ON public.new_books USING btree (shop_id, COALESCE(closed_on, business_date), id);
CREATE INDEX new_books_open ON public.new_books USING btree (shop_id, id) WHERE (closed_on IS NULL);
CREATE INDEX offline_differences_sale ON public.offline_differences USING btree (sale_id);
CREATE INDEX offline_sales_open ON public.offline_sales USING btree (sale_id) WHERE open;
CREATE INDEX old_debt_changes_sale ON public.old_debt_changes USING btree (sale_id);
CREATE INDEX old_supplier_debt_changes_purchase ON public.old_supplier_debt_changes USING btree (purchase_id);
CREATE INDEX order_lines_order ON public.order_lines USING btree (order_id);
CREATE INDEX order_work_day ON public.order_work USING btree (business_date);
CREATE UNIQUE INDEX order_work_now ON public.order_work USING btree (order_id, person_id) WHERE (finished_at IS NULL);
CREATE INDEX order_work_order ON public.order_work USING btree (order_id);
CREATE INDEX orders_customer ON public.orders USING btree (customer_id, id) WHERE (customer_id IS NOT NULL);
CREATE INDEX orders_day ON public.orders USING btree (shop_id, COALESCE(closed_on, business_date), id);
CREATE INDEX orders_delivery ON public.orders USING btree (delivery_id);
CREATE INDEX orders_open ON public.orders USING btree (shop_id, id) WHERE (closed_on IS NULL);
CREATE INDEX owed_goods_day ON public.owed_goods USING btree (shop_id, business_date, id);
CREATE INDEX owed_goods_open ON public.owed_goods USING btree (shop_id, id) WHERE ((delivered_at IS NULL) AND (cancelled_reason IS NULL));
CREATE INDEX parked_owner ON public.parked USING btree (user_id, shop_id, kind);
CREATE UNIQUE INDEX payment_methods_box_key ON public.payment_methods USING btree (box) WHERE box;
CREATE UNIQUE INDEX payment_methods_cash ON public.payment_methods USING btree (cash) WHERE cash;
CREATE UNIQUE INDEX payment_methods_name_key ON public.payment_methods USING btree (lower(name));
CREATE INDEX photo_links_photo ON public.photo_links USING btree (photo_id);
CREATE INDEX photo_links_shop ON public.photo_links USING btree (shop_id, id);
CREATE INDEX photos_waiting ON public.photos USING btree (created_at) WHERE waiting;
CREATE INDEX price_changes_product ON public.price_changes USING btree (product_id, id);
CREATE INDEX price_copies_changes ON public.price_copies USING btree (id) WHERE (change IS NOT NULL);
CREATE UNIQUE INDEX products_barcode_key ON public.products USING btree (lower(barcode));
CREATE INDEX products_base ON public.products USING btree (base_product_id) WHERE (base_product_id IS NOT NULL);
CREATE UNIQUE INDEX products_code_key ON public.products USING btree (lower(code));
CREATE INDEX products_version ON public.products USING btree (version);
CREATE INDEX purchase_lines_product ON public.purchase_lines USING btree (product_id, id);
CREATE INDEX purchase_lines_purchase ON public.purchase_lines USING btree (purchase_id);
CREATE INDEX purchase_return_lines_bought ON public.purchase_return_lines USING btree (purchase_line_id);
CREATE INDEX purchase_return_lines_return ON public.purchase_return_lines USING btree (return_id);
CREATE INDEX purchase_returns_open ON public.purchase_returns USING btree (supplier_id, shop_id) WHERE ((NOT voided) AND ((received_cents + credited_cents) < total_cents));
CREATE INDEX purchase_returns_purchase ON public.purchase_returns USING btree (purchase_id) WHERE (NOT voided);
CREATE INDEX purchase_returns_shop_date ON public.purchase_returns USING btree (shop_id, business_date, id);
CREATE INDEX purchases_freight ON public.purchases USING btree (shop_id, freight_date) WHERE ((NOT voided) AND (freight_cents > 0));
CREATE INDEX purchases_old_debts ON public.purchases USING btree (id) WHERE old_debt;
CREATE INDEX purchases_shop_date ON public.purchases USING btree (shop_id, business_date, id);
CREATE INDEX purchases_unpaid ON public.purchases USING btree (supplier_id, shop_id) WHERE ((NOT voided) AND ((paid_cents + credited_cents) < goods_cents));
CREATE INDEX receipt_shares_sale ON public.receipt_shares USING btree (sale_id);
CREATE INDEX receipts_sale ON public.receipts USING btree (sale_id);
CREATE INDEX receipts_shop_date ON public.receipts USING btree (shop_id, business_date, id);
CREATE INDEX sale_credits_sale ON public.sale_credits USING btree (sale_id);
CREATE INDEX sale_lines_sale ON public.sale_lines USING btree (sale_id);
CREATE INDEX sale_return_lines_broken ON public.sale_return_lines USING btree (id) WHERE (broken_left > 0);
CREATE INDEX sale_return_lines_return ON public.sale_return_lines USING btree (return_id);
CREATE INDEX sale_return_lines_sale_line ON public.sale_return_lines USING btree (sale_line_id);
CREATE INDEX sale_returns_sale ON public.sale_returns USING btree (sale_id);
CREATE INDEX sale_returns_shop_date ON public.sale_returns USING btree (shop_id, business_date, id);
CREATE UNIQUE INDEX sale_steps_now ON public.sale_steps USING btree (sale_id, step) WHERE (taken_back_at IS NULL);
CREATE INDEX sales_customer ON public.sales USING btree (customer_id, business_date, id) WHERE (customer_id IS NOT NULL);
CREATE INDEX sales_old_debts ON public.sales USING btree (id) WHERE old_debt;
CREATE INDEX sales_shop_date ON public.sales USING btree (shop_id, business_date, id);
CREATE INDEX sales_unpaid ON public.sales USING btree (customer_id, shop_id, business_date, total_cents, paid_cents, credited_cents) WHERE ((paid_cents + credited_cents) < total_cents);
CREATE UNIQUE INDEX short_names_short_key ON public.short_names USING btree (short);
CREATE INDEX stock_adjustments_shop_date ON public.stock_adjustments USING btree (shop_id, business_date, id);
CREATE INDEX stock_below_zero ON public.stock USING btree (shop_id) WHERE below_zero;
CREATE INDEX stock_check_lines_check ON public.stock_check_lines USING btree (check_id);
CREATE UNIQUE INDEX stock_check_lines_open ON public.stock_check_lines USING btree (shop_id, product_id) WHERE (status = 'open'::text);
CREATE INDEX stock_checks_day ON public.stock_checks USING btree (business_date, shop_id, id);
CREATE INDEX stock_moves_days ON public.stock_moves USING brin (business_date) WITH (pages_per_range='32', autosummarize='on');
CREATE INDEX stock_moves_not_sold ON public.stock_moves USING btree (product_id, shop_id, id) INCLUDE (qty) WHERE (kind <> 'sale'::text);
CREATE INDEX stock_moves_product ON public.stock_moves USING btree (product_id, id);
CREATE INDEX stock_moves_ref ON public.stock_moves USING btree (kind, ref_id);
CREATE INDEX stock_moves_void ON public.stock_moves USING btree (product_id, id) WHERE (kind = 'void'::text);
CREATE INDEX supplier_credits_purchase ON public.supplier_credits USING btree (purchase_id);
CREATE INDEX supplier_payments_purchase ON public.supplier_payments USING btree (purchase_id);
CREATE INDEX supplier_payments_shop_date ON public.supplier_payments USING btree (shop_id, business_date, id);
CREATE INDEX supplier_refunds_return ON public.supplier_refunds USING btree (return_id);
CREATE INDEX supplier_refunds_shop_date ON public.supplier_refunds USING btree (shop_id, business_date, id);
CREATE INDEX suppliers_phone ON public.suppliers USING btree (phone);
CREATE INDEX transfer_events_transfer ON public.transfer_events USING btree (transfer_id);
CREATE INDEX transfer_lines_open ON public.transfer_lines USING btree (transfer_id) WHERE ((left_qty > 0) OR (counted_qty > (received_qty + ignored_qty)));
CREATE INDEX transfer_lines_way ON public.transfer_lines USING btree (product_id) WHERE (left_qty > 0);
CREATE INDEX transfers_from ON public.transfers USING btree (shop_id, business_date);
CREATE INDEX transfers_last ON public.transfers USING btree (last_date);
CREATE INDEX transfers_to ON public.transfers USING btree (to_shop_id, business_date);
CREATE UNIQUE INDEX users_owner ON public.users USING btree (role) WHERE (role = 'owner'::text);
CREATE TRIGGER bank_accounts_changed BEFORE UPDATE ON public.bank_accounts FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER customer_groups_changed BEFORE UPDATE ON public.customer_groups FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER customers_changed BEFORE UPDATE ON public.customers FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER expense_voided AFTER UPDATE OF voided ON public.expenses FOR EACH ROW WHEN ((new.voided AND (NOT old.voided))) EXECUTE FUNCTION public.expense_voided();
CREATE TRIGGER expenses_added AFTER INSERT ON public.expenses REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION public.expenses_added();
CREATE TRIGGER new_books_changed BEFORE UPDATE ON public.new_books FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER orders_changed BEFORE UPDATE ON public.orders FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER owed_goods_changed BEFORE UPDATE ON public.owed_goods FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER parked_changed BEFORE UPDATE ON public.parked FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER payment_methods_changed BEFORE UPDATE ON public.payment_methods FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER people_changed BEFORE UPDATE ON public.people FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER product_revised BEFORE INSERT OR UPDATE ON public.products FOR EACH ROW EXECUTE FUNCTION public.product_revised();
CREATE TRIGGER purchase_return_added AFTER INSERT ON public.purchase_returns FOR EACH ROW EXECUTE FUNCTION public.purchase_return_added();
CREATE TRIGGER purchase_return_voided AFTER UPDATE OF voided ON public.purchase_returns FOR EACH ROW WHEN ((new.voided AND (NOT old.voided))) EXECUTE FUNCTION public.purchase_return_voided();
CREATE TRIGGER purchase_undone AFTER UPDATE OF voided ON public.purchases FOR EACH ROW WHEN ((new.voided AND (NOT old.voided))) EXECUTE FUNCTION public.purchase_undone();
CREATE TRIGGER receipt_unmatched AFTER UPDATE OF voided ON public.receipts FOR EACH ROW WHEN ((new.voided AND (NOT old.voided))) EXECUTE FUNCTION public.receipt_unmatched();
CREATE TRIGGER receipt_voided AFTER UPDATE OF voided ON public.receipts FOR EACH ROW WHEN ((new.voided AND (NOT old.voided))) EXECUTE FUNCTION public.receipt_voided();
CREATE TRIGGER receipts_added AFTER INSERT ON public.receipts REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION public.receipts_added();
CREATE TRIGGER returns_added AFTER INSERT ON public.sale_returns REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION public.returns_added();
CREATE TRIGGER sale_owes AFTER UPDATE OF total_cents, paid_cents, credited_cents ON public.sales FOR EACH ROW WHEN ((NOT new.old_debt)) EXECUTE FUNCTION public.sale_owes();
CREATE TRIGGER sales_added AFTER INSERT ON public.sales REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION public.sales_added();
CREATE TRIGGER shops_changed BEFORE UPDATE ON public.shops FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER short_names_changed BEFORE UPDATE ON public.short_names FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER stock_value_moved AFTER INSERT ON public.stock_moves REFERENCING NEW TABLE AS added FOR EACH STATEMENT EXECUTE FUNCTION public.stock_value_moved();
CREATE TRIGGER suppliers_changed BEFORE UPDATE ON public.suppliers FOR EACH ROW EXECUTE FUNCTION public.record_changed();
CREATE TRIGGER users_changed BEFORE UPDATE ON public.users FOR EACH ROW EXECUTE FUNCTION public.record_changed();
ALTER TABLE ONLY public.activity
    ADD CONSTRAINT activity_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.activity
    ADD CONSTRAINT activity_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.agent_calls
    ADD CONSTRAINT agent_calls_agent_id_fkey FOREIGN KEY (agent_id) REFERENCES public.agents(id);
ALTER TABLE ONLY public.agent_codes
    ADD CONSTRAINT agent_codes_agent_id_fkey FOREIGN KEY (agent_id) REFERENCES public.agents(id);
ALTER TABLE ONLY public.agent_codes
    ADD CONSTRAINT agent_codes_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.agent_tokens
    ADD CONSTRAINT agent_tokens_agent_id_fkey FOREIGN KEY (agent_id) REFERENCES public.agents(id);
ALTER TABLE ONLY public.agent_tokens
    ADD CONSTRAINT agent_tokens_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.agents
    ADD CONSTRAINT agents_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_brought_by_fkey FOREIGN KEY (brought_by) REFERENCES public.people(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_cancelled_by_fkey FOREIGN KEY (cancelled_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_supplier_id_fkey FOREIGN KEY (supplier_id) REFERENCES public.suppliers(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_transfer_id_fkey FOREIGN KEY (transfer_id) REFERENCES public.transfers(id);
ALTER TABLE ONLY public.arrivals
    ADD CONSTRAINT arrivals_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.attendance_events
    ADD CONSTRAINT attendance_events_attendance_id_fkey FOREIGN KEY (attendance_id) REFERENCES public.attendance(id);
ALTER TABLE ONLY public.attendance_events
    ADD CONSTRAINT attendance_events_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.attendance_events
    ADD CONSTRAINT attendance_events_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.attendance
    ADD CONSTRAINT attendance_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id);
ALTER TABLE ONLY public.attendance
    ADD CONSTRAINT attendance_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.bank_accounts
    ADD CONSTRAINT bank_accounts_method_id_fkey FOREIGN KEY (method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.bank_imports
    ADD CONSTRAINT bank_imports_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.bank_accounts(id);
ALTER TABLE ONLY public.bank_imports
    ADD CONSTRAINT bank_imports_undone_by_fkey FOREIGN KEY (undone_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.bank_imports
    ADD CONSTRAINT bank_imports_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.bank_lines
    ADD CONSTRAINT bank_lines_account_id_fkey FOREIGN KEY (account_id) REFERENCES public.bank_accounts(id);
ALTER TABLE ONLY public.bank_lines
    ADD CONSTRAINT bank_lines_import_id_fkey FOREIGN KEY (import_id) REFERENCES public.bank_imports(id);
ALTER TABLE ONLY public.bank_match_items
    ADD CONSTRAINT bank_match_items_line_id_fkey FOREIGN KEY (line_id) REFERENCES public.bank_lines(id);
ALTER TABLE ONLY public.bank_match_items
    ADD CONSTRAINT bank_match_items_match_id_fkey FOREIGN KEY (match_id) REFERENCES public.bank_matches(id);
ALTER TABLE ONLY public.bank_match_items
    ADD CONSTRAINT bank_match_items_receipt_id_fkey FOREIGN KEY (receipt_id) REFERENCES public.receipts(id);
ALTER TABLE ONLY public.bank_matches
    ADD CONSTRAINT bank_matches_undone_by_fkey FOREIGN KEY (undone_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.bank_matches
    ADD CONSTRAINT bank_matches_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.broken_checks
    ADD CONSTRAINT broken_checks_return_line_id_fkey FOREIGN KEY (return_line_id) REFERENCES public.sale_return_lines(id);
ALTER TABLE ONLY public.broken_checks
    ADD CONSTRAINT broken_checks_to_shop_id_fkey FOREIGN KEY (to_shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.broken_checks
    ADD CONSTRAINT broken_checks_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.cash_counts
    ADD CONSTRAINT cash_counts_accepted_by_fkey FOREIGN KEY (accepted_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.cash_counts
    ADD CONSTRAINT cash_counts_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.cash_counts
    ADD CONSTRAINT cash_counts_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_from_shop_id_fkey FOREIGN KEY (from_shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_to_shop_id_fkey FOREIGN KEY (to_shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.cash_moves
    ADD CONSTRAINT cash_moves_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.counters
    ADD CONSTRAINT counters_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.customer_group_members
    ADD CONSTRAINT customer_group_members_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.customer_group_members
    ADD CONSTRAINT customer_group_members_group_id_fkey FOREIGN KEY (group_id) REFERENCES public.customer_groups(id);
ALTER TABLE ONLY public.customer_groups
    ADD CONSTRAINT customer_groups_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.day_totals
    ADD CONSTRAINT day_totals_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.deliveries
    ADD CONSTRAINT deliveries_cancelled_by_fkey FOREIGN KEY (cancelled_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.deliveries
    ADD CONSTRAINT deliveries_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id);
ALTER TABLE ONLY public.deliveries
    ADD CONSTRAINT deliveries_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.deliveries
    ADD CONSTRAINT deliveries_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.delivery_orders
    ADD CONSTRAINT delivery_orders_delivery_id_fkey FOREIGN KEY (delivery_id) REFERENCES public.deliveries(id);
ALTER TABLE ONLY public.delivery_orders
    ADD CONSTRAINT delivery_orders_order_id_fkey FOREIGN KEY (order_id) REFERENCES public.orders(id);
ALTER TABLE ONLY public.delivery_photos
    ADD CONSTRAINT delivery_photos_delivery_id_fkey FOREIGN KEY (delivery_id) REFERENCES public.deliveries(id);
ALTER TABLE ONLY public.expenses
    ADD CONSTRAINT expenses_method_id_fkey FOREIGN KEY (method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.expenses
    ADD CONSTRAINT expenses_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.expenses
    ADD CONSTRAINT expenses_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.known_costs
    ADD CONSTRAINT known_costs_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_answered_by_fkey FOREIGN KEY (answered_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_event_id_fkey FOREIGN KEY (event_id) REFERENCES public.attendance_events(id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.late_scans
    ADD CONSTRAINT late_scans_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_answered_by_fkey FOREIGN KEY (answered_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_book_id_fkey FOREIGN KEY (book_id) REFERENCES public.new_books(id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_order_id_fkey FOREIGN KEY (order_id) REFERENCES public.orders(id);
ALTER TABLE ONLY public.new_book_customers
    ADD CONSTRAINT new_book_customers_told_by_fkey FOREIGN KEY (told_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.new_books
    ADD CONSTRAINT new_books_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.new_books
    ADD CONSTRAINT new_books_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.new_books
    ADD CONSTRAINT new_books_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.offline_differences
    ADD CONSTRAINT offline_differences_other_sale_id_fkey FOREIGN KEY (other_sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.offline_differences
    ADD CONSTRAINT offline_differences_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.offline_differences
    ADD CONSTRAINT offline_differences_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.offline_sales(sale_id);
ALTER TABLE ONLY public.offline_passes
    ADD CONSTRAINT offline_passes_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.offline_passes
    ADD CONSTRAINT offline_passes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_pass_id_fkey FOREIGN KEY (pass_id) REFERENCES public.offline_passes(id);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.offline_sales
    ADD CONSTRAINT offline_sales_seen_by_fkey FOREIGN KEY (seen_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.old_debt_changes
    ADD CONSTRAINT old_debt_changes_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.old_debt_changes
    ADD CONSTRAINT old_debt_changes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.old_supplier_debt_changes
    ADD CONSTRAINT old_supplier_debt_changes_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.old_supplier_debt_changes
    ADD CONSTRAINT old_supplier_debt_changes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.order_lines
    ADD CONSTRAINT order_lines_order_id_fkey FOREIGN KEY (order_id) REFERENCES public.orders(id);
ALTER TABLE ONLY public.order_lines
    ADD CONSTRAINT order_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.order_lines
    ADD CONSTRAINT order_lines_stock_product_id_fkey FOREIGN KEY (stock_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.order_sales
    ADD CONSTRAINT order_sales_order_id_fkey FOREIGN KEY (order_id) REFERENCES public.orders(id);
ALTER TABLE ONLY public.order_sales
    ADD CONSTRAINT order_sales_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.order_work
    ADD CONSTRAINT order_work_order_id_fkey FOREIGN KEY (order_id) REFERENCES public.orders(id);
ALTER TABLE ONLY public.order_work
    ADD CONSTRAINT order_work_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id);
ALTER TABLE ONLY public.order_work
    ADD CONSTRAINT order_work_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_cancelled_by_fkey FOREIGN KEY (cancelled_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_delivery_id_fkey FOREIGN KEY (delivery_id) REFERENCES public.deliveries(id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.orders
    ADD CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_cancelled_by_fkey FOREIGN KEY (cancelled_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_delivered_by_fkey FOREIGN KEY (delivered_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.owed_goods
    ADD CONSTRAINT owed_goods_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.parked
    ADD CONSTRAINT parked_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.parked
    ADD CONSTRAINT parked_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.people
    ADD CONSTRAINT people_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.photo_files
    ADD CONSTRAINT photo_files_photo_id_fkey FOREIGN KEY (photo_id) REFERENCES public.photos(id) ON DELETE CASCADE;
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_added_by_fkey FOREIGN KEY (added_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_photo_id_fkey FOREIGN KEY (photo_id) REFERENCES public.photos(id);
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_removed_by_fkey FOREIGN KEY (removed_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.photo_links
    ADD CONSTRAINT photo_links_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.photos
    ADD CONSTRAINT photos_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.photos
    ADD CONSTRAINT photos_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.price_changes
    ADD CONSTRAINT price_changes_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.price_changes
    ADD CONSTRAINT price_changes_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.price_copies
    ADD CONSTRAINT price_copies_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.prices
    ADD CONSTRAINT prices_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.products
    ADD CONSTRAINT products_base_product_id_fkey FOREIGN KEY (base_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.purchase_lines
    ADD CONSTRAINT purchase_lines_first_purchase_id_fkey FOREIGN KEY (first_purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.purchase_lines
    ADD CONSTRAINT purchase_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.purchase_lines
    ADD CONSTRAINT purchase_lines_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.purchase_lines
    ADD CONSTRAINT purchase_lines_stock_product_id_fkey FOREIGN KEY (stock_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.purchase_return_lines
    ADD CONSTRAINT purchase_return_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.purchase_return_lines
    ADD CONSTRAINT purchase_return_lines_purchase_line_id_fkey FOREIGN KEY (purchase_line_id) REFERENCES public.purchase_lines(id);
ALTER TABLE ONLY public.purchase_return_lines
    ADD CONSTRAINT purchase_return_lines_return_id_fkey FOREIGN KEY (return_id) REFERENCES public.purchase_returns(id);
ALTER TABLE ONLY public.purchase_return_lines
    ADD CONSTRAINT purchase_return_lines_stock_product_id_fkey FOREIGN KEY (stock_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_supplier_id_fkey FOREIGN KEY (supplier_id) REFERENCES public.suppliers(id);
ALTER TABLE ONLY public.purchase_returns
    ADD CONSTRAINT purchase_returns_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_freight_method_id_fkey FOREIGN KEY (freight_method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_supplier_id_fkey FOREIGN KEY (supplier_id) REFERENCES public.suppliers(id);
ALTER TABLE ONLY public.purchases
    ADD CONSTRAINT purchases_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.receipt_shares
    ADD CONSTRAINT receipt_shares_receipt_id_fkey FOREIGN KEY (receipt_id) REFERENCES public.receipts(id);
ALTER TABLE ONLY public.receipt_shares
    ADD CONSTRAINT receipt_shares_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_method_id_fkey FOREIGN KEY (method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.receipts
    ADD CONSTRAINT receipts_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.right_costs
    ADD CONSTRAINT right_costs_sale_line_id_fkey FOREIGN KEY (sale_line_id) REFERENCES public.sale_lines(id);
ALTER TABLE ONLY public.said_sellers
    ADD CONSTRAINT said_sellers_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.said_sellers
    ADD CONSTRAINT said_sellers_supplier_id_fkey FOREIGN KEY (supplier_id) REFERENCES public.suppliers(id);
ALTER TABLE ONLY public.sale_credits
    ADD CONSTRAINT sale_credits_return_id_fkey FOREIGN KEY (return_id) REFERENCES public.sale_returns(id);
ALTER TABLE ONLY public.sale_credits
    ADD CONSTRAINT sale_credits_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.sale_lines
    ADD CONSTRAINT sale_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.sale_lines
    ADD CONSTRAINT sale_lines_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.sale_lines
    ADD CONSTRAINT sale_lines_stock_product_id_fkey FOREIGN KEY (stock_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.sale_return_lines
    ADD CONSTRAINT sale_return_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.sale_return_lines
    ADD CONSTRAINT sale_return_lines_return_id_fkey FOREIGN KEY (return_id) REFERENCES public.sale_returns(id);
ALTER TABLE ONLY public.sale_return_lines
    ADD CONSTRAINT sale_return_lines_sale_line_id_fkey FOREIGN KEY (sale_line_id) REFERENCES public.sale_lines(id);
ALTER TABLE ONLY public.sale_return_lines
    ADD CONSTRAINT sale_return_lines_stock_product_id_fkey FOREIGN KEY (stock_product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_refund_method_id_fkey FOREIGN KEY (refund_method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.sale_returns
    ADD CONSTRAINT sale_returns_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.sale_steps
    ADD CONSTRAINT sale_steps_marked_by_fkey FOREIGN KEY (marked_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.sale_steps
    ADD CONSTRAINT sale_steps_sale_id_fkey FOREIGN KEY (sale_id) REFERENCES public.sales(id);
ALTER TABLE ONLY public.sale_steps
    ADD CONSTRAINT sale_steps_taken_back_by_fkey FOREIGN KEY (taken_back_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.sales
    ADD CONSTRAINT sales_customer_id_fkey FOREIGN KEY (customer_id) REFERENCES public.customers(id);
ALTER TABLE ONLY public.sales
    ADD CONSTRAINT sales_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.sales
    ADD CONSTRAINT sales_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.sessions
    ADD CONSTRAINT sessions_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.stock_adjustments
    ADD CONSTRAINT stock_adjustments_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.stock_adjustments
    ADD CONSTRAINT stock_adjustments_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.stock_adjustments
    ADD CONSTRAINT stock_adjustments_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.stock_check_lines
    ADD CONSTRAINT stock_check_lines_answered_by_fkey FOREIGN KEY (answered_by) REFERENCES public.users(id);
ALTER TABLE ONLY public.stock_check_lines
    ADD CONSTRAINT stock_check_lines_check_id_fkey FOREIGN KEY (check_id) REFERENCES public.stock_checks(id);
ALTER TABLE ONLY public.stock_check_lines
    ADD CONSTRAINT stock_check_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.stock_check_lines
    ADD CONSTRAINT stock_check_lines_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.stock_check_people
    ADD CONSTRAINT stock_check_people_check_id_fkey FOREIGN KEY (check_id) REFERENCES public.stock_checks(id);
ALTER TABLE ONLY public.stock_check_people
    ADD CONSTRAINT stock_check_people_person_id_fkey FOREIGN KEY (person_id) REFERENCES public.people(id);
ALTER TABLE ONLY public.stock_checks
    ADD CONSTRAINT stock_checks_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.stock_checks
    ADD CONSTRAINT stock_checks_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.stock_moves
    ADD CONSTRAINT stock_moves_adjustment_id_fkey FOREIGN KEY (adjustment_id) REFERENCES public.stock_adjustments(id);
ALTER TABLE ONLY public.stock_moves
    ADD CONSTRAINT stock_moves_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.stock_moves
    ADD CONSTRAINT stock_moves_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.stock_moves
    ADD CONSTRAINT stock_moves_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.stock
    ADD CONSTRAINT stock_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.stock
    ADD CONSTRAINT stock_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.supplier_credits
    ADD CONSTRAINT supplier_credits_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.supplier_credits
    ADD CONSTRAINT supplier_credits_return_id_fkey FOREIGN KEY (return_id) REFERENCES public.purchase_returns(id);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_method_id_fkey FOREIGN KEY (method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_purchase_id_fkey FOREIGN KEY (purchase_id) REFERENCES public.purchases(id);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.supplier_payments
    ADD CONSTRAINT supplier_payments_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_method_id_fkey FOREIGN KEY (method_id) REFERENCES public.payment_methods(id);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_return_id_fkey FOREIGN KEY (return_id) REFERENCES public.purchase_returns(id);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.supplier_refunds
    ADD CONSTRAINT supplier_refunds_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.transfer_events
    ADD CONSTRAINT transfer_events_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.transfer_events
    ADD CONSTRAINT transfer_events_transfer_id_fkey FOREIGN KEY (transfer_id) REFERENCES public.transfers(id);
ALTER TABLE ONLY public.transfer_events
    ADD CONSTRAINT transfer_events_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.transfer_lines
    ADD CONSTRAINT transfer_lines_product_id_fkey FOREIGN KEY (product_id) REFERENCES public.products(id);
ALTER TABLE ONLY public.transfer_lines
    ADD CONSTRAINT transfer_lines_transfer_id_fkey FOREIGN KEY (transfer_id) REFERENCES public.transfers(id);
ALTER TABLE ONLY public.transfers
    ADD CONSTRAINT transfers_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.transfers
    ADD CONSTRAINT transfers_to_shop_id_fkey FOREIGN KEY (to_shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.transfers
    ADD CONSTRAINT transfers_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.user_shops
    ADD CONSTRAINT user_shops_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
ALTER TABLE ONLY public.user_shops
    ADD CONSTRAINT user_shops_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.voids
    ADD CONSTRAINT voids_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id);
ALTER TABLE ONLY public.work_hours
    ADD CONSTRAINT work_hours_shop_id_fkey FOREIGN KEY (shop_id) REFERENCES public.shops(id);
