-- Three years of made-up sales in six shops, for trying a new server. See run.sh.
\set ON_ERROR_STOP 1
SET session_replication_role = replica;
SET synchronous_commit = off;
SET maintenance_work_mem='512MB'; SET work_mem='256MB';
SELECT setseed(0.42);
INSERT INTO shops (id, code, name, sell_without_stock) SELECT i, 'S'||i, 'Shop '||i, true FROM generate_series(1,6) i;
INSERT INTO customers (id,name,phone,search_text) SELECT i,'Customer '||i,'09'||(100000000+i),'customer'||i FROM generate_series(1,5000) i;
INSERT INTO suppliers (id,name,phone,search_text) SELECT i,'Supplier '||i,'09'||(200000000+i),'supplier'||i FROM generate_series(1,100) i;
CREATE UNLOGGED TABLE g_cost AS SELECT i AS p, 100*(5+(i*7919)%300)::bigint AS c FROM generate_series(1,20000) i;
ALTER TABLE g_cost ADD PRIMARY KEY (p);
INSERT INTO products (id,code,barcode,name,brand,product_group,sale_unit,purchase_unit,search_text,version)
 SELECT p,'C'||p,'885'||lpad(p::text,10,'0'),'Pen '||(p%1000)||' kind '||p,'Brand '||(p%50),'Group '||(p%20),'pcs','pcs','pen'||(p%1000)||'kind'||p||'c'||p||'brand'||(p%50),p FROM g_cost;
SELECT setval('product_versions',20000);
INSERT INTO prices SELECT p,l,c*(130-l*5)/100 FROM g_cost, generate_series(1,5) l;
DROP INDEX sale_lines_sale, stock_moves_product, stock_moves_ref, sales_shop_date, sales_unpaid, receipts_sale, receipts_shop_date;
-- 2000 sales a day for three years, five lines each, popular products more often
CREATE UNLOGGED TABLE g_sale AS SELECT i AS id, (i-1)/2000 AS day, 1+(i%6) AS shop, (i%20=0) AS credit FROM generate_series(1,2190000) i;
CREATE UNLOGGED TABLE g_line AS SELECT (s.id-1)*5+n AS id, s.id AS sale, s.day, s.shop, 1+floor(20000*power(random(),3))::bigint AS p, 1+floor(random()*4)::bigint AS q FROM g_sale s, generate_series(1,5) n;
INSERT INTO sale_lines (id,sale_id,product_id,qty,list_price_cents,unit_price_cents,amount_cents,cost_cents,price_level)
 SELECT l.id,l.sale,l.p,l.q,c*125/100,c*125/100,l.q*(c*125/100),l.q*c,1 FROM g_line l JOIN g_cost USING(p) ORDER BY l.id;
INSERT INTO sales (id,number,shop_id,customer_id,user_id,business_date,created_at,total_cents,paid_cents)
 SELECT s.id,'S'||s.shop||'-'||s.id,s.shop,CASE WHEN credit THEN 1+s.id%5000 END,1,CURRENT_DATE-1095+s.day::int,0,t.a,CASE WHEN credit AND s.id%200=0 THEN 0 ELSE t.a END
 FROM g_sale s JOIN (SELECT sale_id,SUM(amount_cents) a FROM sale_lines GROUP BY 1) t ON t.sale_id=s.id ORDER BY s.id;
INSERT INTO receipts (number,shop_id,sale_id,user_id,business_date,amount_cents,method_id) SELECT 'R'||id,shop_id,id,1,business_date,paid_cents,1 FROM sales WHERE paid_cents>0 ORDER BY id;
-- 20 purchases a day of ten products
CREATE UNLOGGED TABLE g_pl AS SELECT (i-1)*10+n AS id, i AS pur, (i-1)/20 AS day, 1+(i%6) AS shop, (1+floor(2000*random())::bigint)*10-10+n AS p, 24::bigint AS q FROM generate_series(1,21900) i, generate_series(1,10) n;
INSERT INTO purchase_lines (id,purchase_id,product_id,purchase_qty,stock_qty,unit_price_cents,amount_cents,freight_cents)
 SELECT id,pur,p,q,q,c+100,q*(c+100),1 FROM g_pl JOIN g_cost USING(p) ORDER BY id;
INSERT INTO purchases (id,number,shop_id,supplier_id,user_id,business_date,goods_cents,freight_cents,paid_cents,freight_method_id,freight_date,created_at)
 SELECT purchase_id,'P'||purchase_id,1+purchase_id%6,1+purchase_id%100,1,CURRENT_DATE-1095+((purchase_id-1)/20)::int,SUM(amount_cents),10,SUM(amount_cents),1,CURRENT_DATE-1095+((purchase_id-1)/20)::int,1798000000 FROM purchase_lines GROUP BY 1 ORDER BY 1;
INSERT INTO supplier_payments (number,shop_id,purchase_id,user_id,business_date,amount_cents,method_id) SELECT 'SP'||id,shop_id,id,1,business_date,goods_cents,1 FROM purchases;
INSERT INTO stock_moves (shop_id,product_id,business_date,kind,qty,value_cents,user_id,created_at)
 SELECT s,p,CURRENT_DATE-1095,'opening',1000000,1000000*c,1,0 FROM generate_series(1,6) s, g_cost;
INSERT INTO stock_moves (shop_id,product_id,business_date,kind,ref_id,line_id,qty,value_cents,user_id,created_at)
 SELECT shop,p,d,k,r,l,q,v,1,0 FROM (
  SELECT shop,p,CURRENT_DATE-1095+day::int d,'purchase' k,pur r,NULL::bigint l,q,q*(c+100)+1 v,day,0 o,id FROM g_pl JOIN g_cost USING(p)
  UNION ALL SELECT shop,p,CURRENT_DATE-1095+day::int,'sale',sale,id,-q,-q*c,day,1,id FROM g_line JOIN g_cost USING(p)) x ORDER BY day,o,id;
INSERT INTO stock (shop_id,product_id,qty,value_cents,layers)
 SELECT o.shop_id,o.product_id,o.q+COALESCE(b.q,0),o.v+COALESCE(b.v,0),ARRAY[o.q,o.v]||COALESCE(b.l,'{}') FROM
  (SELECT shop_id,product_id,SUM(qty)::bigint q,SUM(value_cents)::bigint v FROM stock_moves WHERE kind<>'purchase' GROUP BY 1,2) o
  LEFT JOIN (SELECT shop_id,product_id,SUM(qty)::bigint q,SUM(value_cents)::bigint v,array_agg(x ORDER BY id,n) l FROM stock_moves, LATERAL (VALUES (1,qty),(2,value_cents)) t(n,x) WHERE kind='purchase' GROUP BY 1,2) b USING(shop_id,product_id);
UPDATE stock s SET qty=o.q,value_cents=o.v FROM (SELECT shop_id,product_id,SUM(qty)::bigint q,SUM(value_cents)::bigint v FROM stock_moves GROUP BY 1,2) o WHERE (o.shop_id,o.product_id)=(s.shop_id,s.product_id);
INSERT INTO known_costs SELECT DISTINCT ON (product_id) product_id,qty,value_cents,true FROM stock_moves WHERE qty>0 ORDER BY product_id,id DESC;
CREATE INDEX sale_lines_sale ON sale_lines(sale_id);
CREATE INDEX stock_moves_product ON stock_moves(product_id, id);
CREATE INDEX stock_moves_ref ON stock_moves(kind, ref_id);
CREATE INDEX sales_shop_date ON sales(shop_id, business_date, id);
CREATE INDEX sales_unpaid ON sales(customer_id, shop_id, business_date, total_cents, paid_cents, credited_cents) WHERE paid_cents + credited_cents < total_cents;
CREATE INDEX receipts_sale ON receipts(sale_id);
CREATE INDEX receipts_shop_date ON receipts(shop_id, business_date, id);
INSERT INTO day_totals (shop_id,business_date,vouchers,sales_cents,due_cents,paid_cents,receipts_cents,sold_qty,sold_cost_cents)
 SELECT s.shop_id,s.business_date,s.n,s.t,s.t-s.p,s.p,s.p,m.q,m.v FROM (SELECT shop_id,business_date,COUNT(*) n,SUM(total_cents) t,SUM(paid_cents) p FROM sales GROUP BY 1,2) s
 JOIN (SELECT shop_id,business_date,-SUM(qty) q,-SUM(value_cents) v FROM stock_moves WHERE kind='sale' GROUP BY 1,2) m USING (shop_id,business_date);
SELECT setval(pg_get_serial_sequence(t,'id'),(xpath('/row/m/text()',query_to_xml('select max(id) m from '||t,true,true,'')))[1]::text::bigint) FROM unnest(ARRAY['shops','customers','suppliers','products','sales','sale_lines','purchases','purchase_lines']) t;
DROP TABLE g_cost,g_sale,g_line,g_pl;
VACUUM ANALYZE;
SELECT pg_size_pretty(pg_database_size(current_database())), (SELECT COUNT(*) FROM stock_moves), (SELECT MAX(cardinality(layers)) FROM stock);
