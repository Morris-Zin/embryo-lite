-- 3,000 accounts with a sign-in each and 600 cards. :word is random and known only to the test.
INSERT INTO users (id, username, password_hash, role, can_see_all_vouchers, can_see_other_shops_stock, can_see_totals, can_see_profit, can_see_costs)
 SELECT 1000+i, 'till'||i, '', 'staff', true, true, true, true, true FROM generate_series(1,3000) i;
INSERT INTO user_shops SELECT 1000+i, 1+i%6 FROM generate_series(1,3000) i;
INSERT INTO sessions (token_hash, user_id, shop_id, expires_at)
 SELECT encode(sha256((:'word'||'-till-'||i)::bytea),'hex'), 1000+i, 1+i%6, 4000000000 FROM generate_series(1,3000) i;
INSERT INTO people (name, shop_id, joined, badge_hash)
 SELECT 'Person '||i, 1+i%6, CURRENT_DATE-100, encode(sha256((:'word'||'-card-'||i)::bytea),'hex') FROM generate_series(1,600) i;
ANALYZE users; ANALYZE sessions; ANALYZE people; ANALYZE user_shops;
